//! Self-service items: the toolbox scripts and library applications an
//! administrator lets the users of chosen devices run from the tray.
//!
//! An item runs with the access of the user who last saved it, its owner,
//! as an automation policy does. A device's user names an item by its ID
//! and nothing else; [`run`] decides here whether the device has it and
//! what it does.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    AgentCommand, DevicePlatform, MAX_SELF_SERVICE_DESCRIPTION_CHARS, MAX_SELF_SERVICE_ITEMS,
    MAX_SELF_SERVICE_NAME_CHARS, ParameterValues, RunAs, ScriptLanguage, SelfServiceItem,
    SelfServiceRequest, SelfServiceRun, UpdateMode, device_user_name, valid_label,
};
use sea_query::{Expr, ExprTrait, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Device, help_requests::device_actor};
use crate::{
    access::Access,
    applications::{
        jobs::{self, RunAction},
        library,
    },
    db::{
        self, Executor,
        tables::{
            SelfServiceItemCompanies, SelfServiceItemTags, SelfServiceItems, ToolboxScripts, Users,
        },
    },
    http::{ApiError, AppState},
    rbac::{self, Permission},
    targets::{Choice, TagMatch, Target, TargetKind},
    toolbox::{self, Source, ToolboxUser},
    users::{self, new_id},
};

/// What an item runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Script {
        script_id: String,
        run_as: RunAs,
        #[serde(default)]
        parameters: ParameterValues,
    },
    /// Installs it.
    Application { application_id: String },
}

impl Action {
    /// What the owner needs, besides `tray.manage`, in every company.
    fn permission(&self) -> Permission {
        match self {
            Self::Script { .. } => Permission::ScriptsRun,
            Self::Application { .. } => Permission::ApplicationsDeploy,
        }
    }
}

/// An item as the website sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub action: Action,
    /// The script's or application's name; `None` once it is gone.
    pub action_name: Option<String>,
    #[serde(flatten)]
    pub target: Target,
    /// The companies' or tags' names in words; `None` for every device.
    pub target_names: Option<String>,
    #[serde(skip)]
    pub owner_user_id: String,
    pub owner: String,
    /// Why no device is offered it, if none is although it is enabled.
    pub problem: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Item {
    /// Whether this is `previous` turned off, and otherwise the same.
    pub fn same_but_off(&self, previous: &Item) -> bool {
        let compared = Item {
            enabled: previous.enabled,
            problem: previous.problem.clone(),
            updated_at: previous.updated_at,
            ..self.clone()
        };
        !self.enabled && compared == *previous
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    name: String,
    description: String,
    enabled: bool,
    kind: String,
    script_id: Option<String>,
    run_as: Option<String>,
    script_parameters: Option<String>,
    application_id: Option<String>,
    target: String,
    tag_match: String,
    owner_user_id: String,
    owner: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl Row {
    fn action(&self) -> Option<Action> {
        match self.kind.as_str() {
            "script" => Some(Action::Script {
                script_id: self.script_id.clone()?,
                run_as: RunAs::parse(self.run_as.as_deref()?)?,
                parameters: crate::script_parameters::stored_values(
                    self.script_parameters.as_deref(),
                ),
            }),
            "application" => Some(Action::Application {
                application_id: self.application_id.clone()?,
            }),
            _ => None,
        }
    }
}

fn grouped(pairs: Vec<(String, String)>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (item_id, other) in pairs {
        map.entry(item_id).or_default().push(other);
    }
    for values in map.values_mut() {
        values.sort();
    }
    map
}

/// What an item's action needs to run, read once for all items.
struct Library {
    /// The shared scripts, by ID.
    scripts: HashMap<String, Script>,
    applications: Vec<library::Application>,
}

struct Script {
    name: String,
    language: Option<ScriptLanguage>,
    parameters: String,
}

impl Library {
    async fn load(executor: &mut impl Executor) -> db::Result<Self> {
        let scripts: Vec<(String, String, String, String)> = executor
            .fetch_all(
                &Query::select()
                    .columns([
                        ToolboxScripts::Id,
                        ToolboxScripts::Name,
                        ToolboxScripts::Language,
                        ToolboxScripts::Parameters,
                    ])
                    .from(ToolboxScripts::Table)
                    .and_where(Expr::col(ToolboxScripts::Shared).eq(true))
                    .to_owned(),
            )
            .await?;
        Ok(Self {
            scripts: scripts
                .into_iter()
                .map(|(id, name, language, parameters)| {
                    let script = Script {
                        name,
                        language: ScriptLanguage::parse(&language),
                        parameters,
                    };
                    (id, script)
                })
                .collect(),
            applications: library::load(executor, None).await?,
        })
    }

    fn name(&self, action: &Action) -> Option<String> {
        match action {
            Action::Script { script_id, .. } => self
                .scripts
                .get(script_id)
                .map(|script| script.name.clone()),
            Action::Application { application_id } => self
                .applications
                .iter()
                .find(|application| application.id == *application_id)
                .map(|application| application.name.clone()),
        }
    }

    /// Whether the action is for devices on `platform`.
    fn runs_on(&self, action: &Action, platform: DevicePlatform) -> bool {
        match action {
            Action::Script { script_id, .. } => self
                .scripts
                .get(script_id)
                .and_then(|script| script.language)
                .is_some_and(|language| language.runs_on(platform)),
            Action::Application { application_id } => self.applications.iter().any(|application| {
                application.id == *application_id && application.runs_on(platform)
            }),
        }
    }
}

/// Every item by name, or only `id`'s, with what stops each from running.
async fn read(
    executor: &mut impl Executor,
    id: Option<&str>,
    names: bool,
) -> db::Result<(Vec<Item>, Library)> {
    let column = |column: SelfServiceItems| (SelfServiceItems::Table, column);
    let mut select = Query::select();
    select
        .columns([
            column(SelfServiceItems::Id),
            column(SelfServiceItems::Name),
            column(SelfServiceItems::Description),
            column(SelfServiceItems::Enabled),
            column(SelfServiceItems::Kind),
            column(SelfServiceItems::ScriptId),
            column(SelfServiceItems::RunAs),
            column(SelfServiceItems::ScriptParameters),
            column(SelfServiceItems::ApplicationId),
            column(SelfServiceItems::Target),
            column(SelfServiceItems::TagMatch),
            column(SelfServiceItems::OwnerUserId),
        ])
        .expr_as(
            Expr::cust("COALESCE(NULLIF(users.display_name, ''), users.email)"),
            "owner",
        )
        .columns([
            column(SelfServiceItems::CreatedAt),
            column(SelfServiceItems::UpdatedAt),
        ])
        .from(SelfServiceItems::Table)
        .left_join(
            Users::Table,
            Expr::col((Users::Table, Users::Id)).equals(column(SelfServiceItems::OwnerUserId)),
        )
        .order_by(column(SelfServiceItems::Name), Order::Asc);
    let mut companies = Query::select();
    companies
        .columns([
            SelfServiceItemCompanies::ItemId,
            SelfServiceItemCompanies::CompanyId,
        ])
        .from(SelfServiceItemCompanies::Table);
    let mut tags = Query::select();
    tags.columns([SelfServiceItemTags::ItemId, SelfServiceItemTags::TagId])
        .from(SelfServiceItemTags::Table);
    if let Some(id) = id {
        select.and_where(Expr::col(column(SelfServiceItems::Id)).eq(id));
        companies.and_where(Expr::col(SelfServiceItemCompanies::ItemId).eq(id));
        tags.and_where(Expr::col(SelfServiceItemTags::ItemId).eq(id));
    }
    let rows: Vec<Row> = executor.fetch_all(&select).await?;
    if rows.is_empty() {
        // Most servers have none, and a tray needs nothing more then.
        let library = Library {
            scripts: HashMap::new(),
            applications: Vec::new(),
        };
        return Ok((Vec::new(), library));
    }
    let companies = grouped(executor.fetch_all(&companies).await?);
    let tags = grouped(executor.fetch_all(&tags).await?);
    let library = Library::load(executor).await?;
    let mut owners: HashMap<String, Option<Access>> = HashMap::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let choice = Choice {
            company_ids: companies.get(&row.id).cloned().unwrap_or_default(),
            tag_ids: tags.get(&row.id).cloned().unwrap_or_default(),
            ..Choice::default()
        };
        let (Some(action), Some(target)) = (
            row.action(),
            Target::from_stored(&row.target, &row.tag_match, choice),
        ) else {
            tracing::error!(item_id = row.id, "a self-service item has unknown values");
            continue;
        };
        if !owners.contains_key(&row.owner_user_id) {
            let access = owner_access(executor, &row.owner_user_id).await?;
            owners.insert(row.owner_user_id.clone(), access);
        }
        let owner = row.owner.unwrap_or_else(|| "A removed user".to_owned());
        let problem = problem(
            &library,
            &action,
            &owner,
            owners.get(&row.owner_user_id).and_then(Option::as_ref),
        );
        let target_names = if names {
            target.names(executor).await?
        } else {
            None
        };
        items.push(Item {
            action_name: library.name(&action),
            id: row.id,
            name: row.name,
            description: row.description,
            enabled: row.enabled,
            action,
            target,
            target_names,
            owner_user_id: row.owner_user_id,
            owner,
            problem,
            created_at: row.created_at,
            updated_at: row.updated_at,
        });
    }
    Ok((items, library))
}

/// The access of an item's owner; `None` for a disabled or removed user.
async fn owner_access(executor: &mut impl Executor, user_id: &str) -> db::Result<Option<Access>> {
    match users::by_id(executor, user_id).await? {
        Some(owner) if !owner.disabled => Ok(Some(rbac::access_of(
            &rbac::user_roles(executor, user_id).await?,
        ))),
        _ => Ok(None),
    }
}

/// Why an item can't run: its script or application is gone, no longer
/// takes the values it has, or its owner lost the access it runs with.
fn problem(
    library: &Library,
    action: &Action,
    owner: &str,
    access: Option<&Access>,
) -> Option<String> {
    match action {
        Action::Script {
            script_id,
            parameters,
            ..
        } => {
            let Some(script) = library.scripts.get(script_id) else {
                return Some("Its script was deleted or is no longer shared".to_owned());
            };
            let declared = crate::script_parameters::declared(script_id, &script.parameters);
            if let Err(problem) =
                crate::script_parameters::check_saved(&declared, parameters.clone())
            {
                return Some(format!(
                    "Its values don't suit the script's parameters: {}",
                    problem.message()
                ));
            }
        }
        Action::Application { .. } => {
            if library.name(action).is_none() {
                return Some("Its application is no longer in the library".to_owned());
            }
        }
    }
    let Some(access) = access else {
        return Some(format!(
            "{owner}, whose access it runs with, was disabled or removed; save the item to run it with your access"
        ));
    };
    // An item can reach devices in every company, so the access it borrows
    // must too.
    let needed = action.permission();
    (!access.everywhere(Permission::TrayManage) || !access.everywhere(needed)).then(|| {
        format!(
            "{owner}, whose access it runs with, no longer has the {} and {needed} permissions in every company; save the item to run it with your access",
            Permission::TrayManage
        )
    })
}

/// Every item, by name, for the website.
pub async fn list(executor: &mut impl Executor) -> db::Result<Vec<Item>> {
    Ok(read(executor, None, true).await?.0)
}

/// The item `id`, if there is one.
pub async fn get(executor: &mut impl Executor, id: &str) -> db::Result<Option<Item>> {
    Ok(read(executor, Some(id), true).await?.0.into_iter().next())
}

/// An item that can run, and where.
#[derive(Debug)]
pub(super) struct Offered {
    item: Item,
    platforms: Vec<DevicePlatform>,
}

impl Offered {
    pub fn listed(&self) -> SelfServiceItem {
        SelfServiceItem {
            id: self.item.id.clone(),
            name: self.item.name.clone(),
            description: self.item.description.clone(),
        }
    }

    fn covers(&self, device: &Device) -> bool {
        self.item.target.covers(&device.target)
            && device
                .platform
                .is_some_and(|platform| self.platforms.contains(&platform))
    }
}

/// The enabled items with no problem, by name.
pub(super) async fn offered(executor: &mut impl Executor) -> db::Result<Vec<Offered>> {
    let (items, library) = read(executor, None, false).await?;
    Ok(items
        .into_iter()
        .filter(|item| item.enabled && item.problem.is_none())
        .map(|item| Offered {
            platforms: [
                DevicePlatform::Windows,
                DevicePlatform::Macos,
                DevicePlatform::Linux,
            ]
            .into_iter()
            .filter(|platform| library.runs_on(&item.action, *platform))
            .collect(),
            item,
        })
        .collect())
}

/// The items `device` has.
pub(super) fn for_device<'a>(
    offered: &'a [Offered],
    device: &'a Device,
) -> impl Iterator<Item = &'a Offered> {
    offered
        .iter()
        .filter(|offered| offered.covers(device))
        .take(MAX_SELF_SERVICE_ITEMS)
}

fn yes() -> bool {
    true
}

/// An item as a request sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub action: Action,
    pub target: TargetKind,
    #[serde(default)]
    pub company_ids: Vec<String>,
    #[serde(default)]
    pub tag_ids: Vec<String>,
    #[serde(default)]
    pub tag_match: TagMatch,
}

/// A checked [`Input`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Valid {
    name: String,
    description: String,
    pub enabled: bool,
    pub action: Action,
    target: Target,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message.into()).with_code("invalid_self_service_item")
}

impl Input {
    pub fn validate(self) -> Result<Valid, ApiError> {
        let name = self.name.trim().to_owned();
        if !valid_label(&name, MAX_SELF_SERVICE_NAME_CHARS) {
            return Err(invalid(format!(
                "an item's name is one line of 1 to {MAX_SELF_SERVICE_NAME_CHARS} characters"
            )));
        }
        let description = self.description.trim().to_owned();
        if !description.is_empty() && !valid_label(&description, MAX_SELF_SERVICE_DESCRIPTION_CHARS)
        {
            return Err(invalid(format!(
                "an item's description is one line of at most {MAX_SELF_SERVICE_DESCRIPTION_CHARS} characters"
            )));
        }
        if !matches!(
            self.target,
            TargetKind::All | TargetKind::Companies | TargetKind::Tags
        ) {
            return Err(invalid(
                "an item is for every device, chosen companies or chosen tags",
            ));
        }
        let target = Target::from_request(
            self.target,
            Choice {
                company_ids: self.company_ids,
                tag_ids: self.tag_ids,
                tag_match: self.tag_match,
                ..Choice::default()
            },
        )
        .map_err(|error| invalid(error.message().to_owned()))?;
        match &self.action {
            Action::Script { script_id, .. } => crate::agents::parse_id(script_id, "script")?,
            Action::Application { application_id } => {
                crate::agents::parse_id(application_id, "application")?
            }
        };
        Ok(Valid {
            name,
            description,
            enabled: self.enabled,
            action: self.action,
            target,
        })
    }
}

impl Valid {
    /// Whether the item could run with `access` on every device.
    pub fn allowed(&self, access: &Access) -> bool {
        access.everywhere(Permission::TrayManage) && access.everywhere(self.action.permission())
    }

    /// Checks that whoever saves the item could run it on every device: it
    /// runs with their access.
    pub fn require(&self, actor: &crate::auth::Authorized) -> Result<(), ApiError> {
        actor.require(Permission::TrayManage)?;
        let needed = self.action.permission();
        actor.require(needed)?;
        if !self.allowed(&actor.access) {
            return Err(ApiError::forbidden(format!(
                "an item runs with your access, so you need the {needed} permission in every company"
            ))
            .with_code("permission_denied"));
        }
        Ok(())
    }

    /// Checks what the item names, and drops empty parameter values.
    async fn check(&mut self, executor: &mut impl Executor) -> Result<(), ApiError> {
        self.target.check_references(executor).await?;
        let library = Library::load(executor).await?;
        match &mut self.action {
            Action::Script {
                script_id,
                parameters,
                ..
            } => {
                let script = library.scripts.get(script_id).ok_or_else(|| {
                    ApiError::not_found("the chosen script no longer exists or isn't shared")
                })?;
                *parameters = crate::script_parameters::check_saved(
                    &crate::script_parameters::declared(script_id, &script.parameters),
                    std::mem::take(parameters),
                )?;
            }
            Action::Application { .. } => {
                if library.name(&self.action).is_none() {
                    return Err(ApiError::not_found(
                        "the chosen application is no longer in the library",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn name_taken() -> ApiError {
    ApiError::conflict("a self-service item already has that name").with_code("name_taken")
}

fn taken_meanwhile(error: sqlx::Error) -> ApiError {
    match &error {
        sqlx::Error::Database(database) if database.is_unique_violation() => name_taken(),
        _ => error.into(),
    }
}

/// Adds the item, or replaces the item `id`, which then runs with
/// `user_id`'s access.
pub async fn save(
    executor: &mut impl Executor,
    id: Option<&str>,
    mut item: Valid,
    user_id: &str,
    now: i64,
) -> Result<Item, ApiError> {
    item.check(executor).await?;
    let mut taken = Query::select();
    taken
        .column(SelfServiceItems::Id)
        .from(SelfServiceItems::Table)
        .and_where(Expr::col(SelfServiceItems::Name).eq(item.name.as_str()));
    if let Some(id) = id {
        taken.and_where(Expr::col(SelfServiceItems::Id).ne(id));
    }
    if executor
        .fetch_optional::<(String,), _>(&taken)
        .await?
        .is_some()
    {
        return Err(name_taken());
    }
    let (kind, script_id, run_as, parameters, application_id) = match &item.action {
        Action::Script {
            script_id,
            run_as,
            parameters,
        } => (
            "script",
            Some(script_id.as_str()),
            Some(run_as.as_str()),
            crate::script_parameters::store_values(parameters),
            None,
        ),
        Action::Application { application_id } => (
            "application",
            None,
            None,
            None,
            Some(application_id.as_str()),
        ),
    };
    let columns: Vec<(SelfServiceItems, Expr)> = vec![
        (SelfServiceItems::Name, item.name.as_str().into()),
        (
            SelfServiceItems::Description,
            item.description.as_str().into(),
        ),
        (SelfServiceItems::Enabled, item.enabled.into()),
        (SelfServiceItems::Kind, kind.into()),
        (SelfServiceItems::ScriptId, script_id.into()),
        (SelfServiceItems::RunAs, run_as.into()),
        (SelfServiceItems::ScriptParameters, parameters.into()),
        (SelfServiceItems::ApplicationId, application_id.into()),
        (SelfServiceItems::Target, item.target.kind().as_str().into()),
        (
            SelfServiceItems::TagMatch,
            item.target.tag_match().as_str().into(),
        ),
        (SelfServiceItems::OwnerUserId, user_id.into()),
        (SelfServiceItems::UpdatedAt, now.into()),
    ];
    let id = match id {
        Some(id) => {
            executor
                .execute(
                    &Query::update()
                        .table(SelfServiceItems::Table)
                        .values(columns)
                        .and_where(Expr::col(SelfServiceItems::Id).eq(id))
                        .to_owned(),
                )
                .await
                .map_err(taken_meanwhile)?;
            executor
                .execute(
                    &Query::delete()
                        .from_table(SelfServiceItemCompanies::Table)
                        .and_where(Expr::col(SelfServiceItemCompanies::ItemId).eq(id))
                        .to_owned(),
                )
                .await?;
            executor
                .execute(
                    &Query::delete()
                        .from_table(SelfServiceItemTags::Table)
                        .and_where(Expr::col(SelfServiceItemTags::ItemId).eq(id))
                        .to_owned(),
                )
                .await?;
            id.to_owned()
        }
        None => {
            let id = new_id();
            let (mut names, mut values): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
            names.extend([SelfServiceItems::Id, SelfServiceItems::CreatedAt]);
            values.extend([id.as_str().into(), now.into()]);
            executor
                .execute(
                    &Query::insert()
                        .into_table(SelfServiceItems::Table)
                        .columns(names)
                        .values_panic(values)
                        .to_owned(),
                )
                .await
                .map_err(taken_meanwhile)?;
            id
        }
    };
    if !item.target.company_ids().is_empty() {
        let mut insert = Query::insert();
        insert.into_table(SelfServiceItemCompanies::Table).columns([
            SelfServiceItemCompanies::ItemId,
            SelfServiceItemCompanies::CompanyId,
        ]);
        for company_id in item.target.company_ids() {
            insert.values_panic([id.as_str().into(), company_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    if !item.target.tag_ids().is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(SelfServiceItemTags::Table)
            .columns([SelfServiceItemTags::ItemId, SelfServiceItemTags::TagId]);
        for tag_id in item.target.tag_ids() {
            insert.values_panic([id.as_str().into(), tag_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    get(executor, &id).await?.ok_or_else(ApiError::internal)
}

pub async fn delete(executor: &mut impl Executor, id: &str) -> db::Result<u64> {
    executor
        .execute(
            &Query::delete()
                .from_table(SelfServiceItems::Table)
                .and_where(Expr::col(SelfServiceItems::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// The items that run `script_id`, by name, with the values they give its
/// parameters.
pub async fn script_values(
    executor: &mut impl Executor,
    script_id: &str,
) -> db::Result<Vec<(String, ParameterValues)>> {
    let rows: Vec<(String, Option<String>)> = executor
        .fetch_all(
            &Query::select()
                .columns([SelfServiceItems::Name, SelfServiceItems::ScriptParameters])
                .from(SelfServiceItems::Table)
                .and_where(Expr::col(SelfServiceItems::ScriptId).eq(script_id))
                .order_by(SelfServiceItems::Name, Order::Asc)
                .to_owned(),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|(name, values)| {
            (
                name,
                crate::script_parameters::stored_values(values.as_deref()),
            )
        })
        .collect())
}

/// The first item, by name, that installs `application_id`.
pub async fn using_application(
    executor: &mut impl Executor,
    application_id: &str,
) -> db::Result<Option<String>> {
    let row: Option<(String,)> = executor
        .fetch_optional(
            &Query::select()
                .column(SelfServiceItems::Name)
                .from(SelfServiceItems::Table)
                .and_where(Expr::col(SelfServiceItems::ApplicationId).eq(application_id))
                .order_by(SelfServiceItems::Name, Order::Asc)
                .limit(1)
                .to_owned(),
        )
        .await?;
    Ok(row.map(|(name,)| name))
}

/// On a run a device's user asked for.
#[derive(Debug, Clone)]
pub struct Asked {
    /// Sent with the run.
    pub run: SelfServiceRun,
    item_id: String,
    owner_user_id: String,
}

impl Asked {
    /// Adds who asked, for which item, to a run's audit metadata.
    pub fn audit(asked: Option<&Self>, metadata: &mut Value) {
        if let Some(asked) = asked {
            metadata["self_service"] = json!({
                "item_id": asked.item_id,
                "item_name": asked.run.name,
                "device_user": asked.run.user.name,
                "device_user_id": asked.run.user.id,
                "owner_user_id": asked.owner_user_id,
            });
        }
    }

    /// The device's user, as a run's history keeps them.
    pub fn device_user(asked: Option<&Self>) -> Option<&str> {
        asked.map(|asked| asked.run.user.name.as_str())
    }
}

/// A device's user asked for an item: runs it, or tells the Agent why not.
pub async fn run(state: &AppState, device_id: &str, mut request: SelfServiceRequest) {
    // Its answer goes back to the Agent, which made it.
    if crate::agents::parse_id(&request.request_id, "request").is_err() {
        tracing::warn!(
            device_id,
            "an Agent sent a self-service request without an ID"
        );
        return;
    }
    request.user.name = device_user_name(&request.user.name);
    let request_id = request.request_id.clone();
    let Err(error) = start(state, device_id, request).await else {
        return;
    };
    tracing::info!(
        device_id,
        request_id,
        error = error.message(),
        "refused a self-service run"
    );
    let refused = AgentCommand::SelfServiceRefused {
        request_id,
        error: refusal(&error).to_owned(),
    };
    // One that doesn't arrive runs out on the Agent, which tells the user.
    let _ = state.agents.send(device_id, refused);
}

/// What the device's user reads. Not the error itself: it may name what the
/// item runs, which is the administrators' business.
fn refusal(error: &ApiError) -> &'static str {
    match error.code() {
        Some("self_service_unavailable") => "This is no longer available on this computer.",
        Some("application_run_running") => {
            "Applications are already being installed or updated on this computer. Try again when that is done."
        }
        Some("not_applicable" | "language_unsupported") => {
            "This can't be installed or run on this computer."
        }
        _ if error.status() == axum::http::StatusCode::TOO_MANY_REQUESTS => {
            "Too much was run on this computer in a short time. Try again in a few minutes."
        }
        _ => "This couldn't be started. Try again later, or ask for help.",
    }
}

async fn start(
    state: &AppState,
    device_id: &str,
    request: SelfServiceRequest,
) -> Result<(), ApiError> {
    if !request.user.valid() {
        return Err(ApiError::bad_request("the request names no user"));
    }
    state
        .support
        .inner
        .runs
        .hit(device_id)
        .map_err(ApiError::rate_limited)?;
    let mut database = &state.database;
    // Read afresh: what an administrator just took away doesn't run.
    let offered = offered(&mut database).await?;
    let unavailable = || {
        ApiError::not_found("the device has no such self-service item")
            .with_code("self_service_unavailable")
    };
    let device = super::device(&mut database, device_id)
        .await?
        .ok_or_else(unavailable)?;
    let item = for_device(&offered, &device)
        .find(|offered| offered.item.id == request.item_id)
        .map(|offered| &offered.item)
        .ok_or_else(unavailable)?;
    let access = owner_access(&mut database, &item.owner_user_id)
        .await?
        .ok_or_else(unavailable)?;
    let actor = device_actor(&request.user.name, &device.name);
    let asked = Asked {
        run: SelfServiceRun {
            request_id: request.request_id,
            user: request.user,
            name: item.name.clone(),
        },
        item_id: item.id.clone(),
        owner_user_id: item.owner_user_id.clone(),
    };
    match &item.action {
        Action::Script {
            script_id,
            run_as,
            parameters,
        } => {
            // With the owner's access, but the user's name in the log.
            let owner = ToolboxUser {
                user_id: item.owner_user_id.clone(),
                permissions: access.permissions(),
                access,
                actor,
            };
            toolbox::start_script_run(
                state,
                &owner,
                device_id,
                script_id,
                *run_as,
                parameters,
                Source::SelfService,
                Some(&asked),
            )
            .await?;
        }
        Action::Application { application_id } => {
            crate::api::applications::start(
                state,
                device_id,
                jobs::Request {
                    action: RunAction::Install,
                    application_ids: vec![application_id.clone()],
                    packages: Vec::new(),
                    mode: UpdateMode::All,
                    inventory: Vec::new(),
                },
                &item.owner_user_id,
                &actor,
                Some(&asked),
            )
            .await?;
        }
    }
    Ok(())
}
