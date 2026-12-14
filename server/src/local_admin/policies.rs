//! Local administrator password policies: which devices have a managed
//! local administrator account, which account it is, and how its password
//! is made and rotated.
//!
//! Policies are kept in an order. A device covered by more than one takes
//! the first enabled one that covers it ([`resolve`]), so a narrow policy
//! (some tags) placed above a broad one (every device) is an exception to
//! it, as in a firewall's rules.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    DevicePlatform, LocalAdminAccount, MAX_LOCAL_ADMIN_PASSWORD_LENGTH,
    MIN_LOCAL_ADMIN_PASSWORD_LENGTH, PasswordCharacterSet, valid_unix_account,
    valid_windows_account,
};
use sea_query::{Expr, ExprTrait, Func, Order, Query};
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        self, Executor,
        tables::{LocalAdminPolicies, LocalAdminPolicyCompanies, LocalAdminPolicyTags},
    },
    http::ApiError,
    targets::{self, Choice, TagMatch, Target, TargetKind},
    users::new_id,
};

pub const MAX_NAME_CHARS: usize = 120;
pub const MAX_ROTATION_DAYS: i64 = 365;
pub const MAX_ROTATE_AFTER_REVEAL_HOURS: i64 = 168;
pub const DEFAULT_PASSWORD_LENGTH: i64 = 20;
pub const DEFAULT_ROTATION_DAYS: i64 = 30;

/// A policy as the website and the API see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Policy {
    pub id: String,
    pub name: String,
    pub position: i64,
    pub enabled: bool,
    #[serde(flatten)]
    pub target: Target,
    /// The companies' or tags' names in words; `None` for every device.
    pub target_names: Option<String>,
    /// `None`: Windows's built-in Administrator, whatever it is called.
    pub windows_account: Option<String>,
    /// `None`: the policy manages no macOS or Linux account.
    pub unix_account: Option<String>,
    pub create_account: bool,
    pub enable_account: bool,
    pub password_length: i64,
    pub character_set: PasswordCharacterSet,
    pub rotation_days: i64,
    pub rotate_after_reveal_hours: Option<i64>,
    /// Bumped when what the policy sets on devices changes.
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Why a device has no managed account, or which account it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Management<'a> {
    /// No enabled policy covers it.
    NoPolicy,
    /// The policy covering it manages no account on its platform: a macOS or
    /// Linux device under a policy without a macOS and Linux account.
    NoAccount(&'a Policy),
    Managed(&'a Policy, LocalAdminAccount),
}

impl Policy {
    /// The account the policy manages on `platform`, if any.
    pub fn account(&self, platform: DevicePlatform) -> Option<LocalAdminAccount> {
        match platform {
            DevicePlatform::Windows => Some(match &self.windows_account {
                Some(name) => LocalAdminAccount::Named { name: name.clone() },
                None => LocalAdminAccount::BuiltinAdministrator,
            }),
            DevicePlatform::Macos | DevicePlatform::Linux => self
                .unix_account
                .as_ref()
                .map(|name| LocalAdminAccount::Named { name: name.clone() }),
        }
    }
}

/// The first enabled policy, in order, that covers `device`, and the
/// account it manages on `platform`. `policies` are in order.
pub fn resolve<'a>(
    policies: &'a [Policy],
    device: &targets::Device,
    platform: DevicePlatform,
) -> Management<'a> {
    let Some(policy) = policies
        .iter()
        .find(|policy| policy.enabled && policy.target.covers(device))
    else {
        return Management::NoPolicy;
    };
    match policy.account(platform) {
        Some(account) => Management::Managed(policy, account),
        None => Management::NoAccount(policy),
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    name: String,
    position: i64,
    enabled: bool,
    target: String,
    tag_match: String,
    windows_account: Option<String>,
    unix_account: Option<String>,
    create_account: bool,
    enable_account: bool,
    password_length: i64,
    character_set: String,
    rotation_days: i64,
    rotate_after_reveal_hours: Option<i64>,
    revision: i64,
    created_at: i64,
    updated_at: i64,
}

fn grouped(pairs: Vec<(String, String)>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (policy_id, other) in pairs {
        map.entry(policy_id).or_default().push(other);
    }
    for values in map.values_mut() {
        values.sort();
    }
    map
}

/// Every policy in order, or only `id`'s. `names` fills in
/// [`Policy::target_names`], which the engine doesn't need.
pub async fn load(
    executor: &mut impl Executor,
    id: Option<&str>,
    names: bool,
) -> db::Result<Vec<Policy>> {
    let mut select = Query::select();
    select
        .columns([
            LocalAdminPolicies::Id,
            LocalAdminPolicies::Name,
            LocalAdminPolicies::Position,
            LocalAdminPolicies::Enabled,
            LocalAdminPolicies::Target,
            LocalAdminPolicies::TagMatch,
            LocalAdminPolicies::WindowsAccount,
            LocalAdminPolicies::UnixAccount,
            LocalAdminPolicies::CreateAccount,
            LocalAdminPolicies::EnableAccount,
            LocalAdminPolicies::PasswordLength,
            LocalAdminPolicies::CharacterSet,
            LocalAdminPolicies::RotationDays,
            LocalAdminPolicies::RotateAfterRevealHours,
            LocalAdminPolicies::Revision,
            LocalAdminPolicies::CreatedAt,
            LocalAdminPolicies::UpdatedAt,
        ])
        .from(LocalAdminPolicies::Table)
        .order_by(LocalAdminPolicies::Position, Order::Asc)
        .order_by(LocalAdminPolicies::CreatedAt, Order::Asc)
        .order_by(LocalAdminPolicies::Id, Order::Asc);
    let mut companies = Query::select();
    companies
        .columns([
            LocalAdminPolicyCompanies::PolicyId,
            LocalAdminPolicyCompanies::CompanyId,
        ])
        .from(LocalAdminPolicyCompanies::Table);
    let mut tags = Query::select();
    tags.columns([LocalAdminPolicyTags::PolicyId, LocalAdminPolicyTags::TagId])
        .from(LocalAdminPolicyTags::Table);
    if let Some(id) = id {
        select.and_where(Expr::col(LocalAdminPolicies::Id).eq(id));
        companies.and_where(Expr::col(LocalAdminPolicyCompanies::PolicyId).eq(id));
        tags.and_where(Expr::col(LocalAdminPolicyTags::PolicyId).eq(id));
    }
    let rows: Vec<Row> = executor.fetch_all(&select).await?;
    let companies = grouped(executor.fetch_all(&companies).await?);
    let tags = grouped(executor.fetch_all(&tags).await?);
    let mut policies = Vec::with_capacity(rows.len());
    for row in rows {
        let choice = Choice {
            company_ids: companies.get(&row.id).cloned().unwrap_or_default(),
            tag_ids: tags.get(&row.id).cloned().unwrap_or_default(),
            ..Choice::default()
        };
        let (Some(target), Some(character_set)) = (
            Target::from_stored(&row.target, &row.tag_match, choice),
            PasswordCharacterSet::parse(&row.character_set),
        ) else {
            tracing::error!(
                policy_id = row.id,
                "a local admin policy has unknown values"
            );
            continue;
        };
        let target_names = if names {
            target.names(executor).await?
        } else {
            None
        };
        policies.push(Policy {
            id: row.id,
            name: row.name,
            position: row.position,
            enabled: row.enabled,
            target,
            target_names,
            windows_account: row.windows_account,
            unix_account: row.unix_account,
            create_account: row.create_account,
            enable_account: row.enable_account,
            password_length: row.password_length,
            character_set,
            rotation_days: row.rotation_days,
            rotate_after_reveal_hours: row.rotate_after_reveal_hours,
            revision: row.revision,
            created_at: row.created_at,
            updated_at: row.updated_at,
        });
    }
    Ok(policies)
}

/// The policy `id`, if there is one.
pub async fn get(executor: &mut impl Executor, id: &str) -> db::Result<Option<Policy>> {
    Ok(load(executor, Some(id), true).await?.into_iter().next())
}

fn yes() -> bool {
    true
}

fn default_length() -> i64 {
    DEFAULT_PASSWORD_LENGTH
}

fn default_days() -> i64 {
    DEFAULT_ROTATION_DAYS
}

fn default_set() -> PasswordCharacterSet {
    PasswordCharacterSet::Complex
}

/// A policy as a request sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyInput {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub target: TargetKind,
    #[serde(default)]
    pub company_ids: Vec<String>,
    #[serde(default)]
    pub tag_ids: Vec<String>,
    #[serde(default)]
    pub tag_match: TagMatch,
    /// Chosen devices aren't a target a policy takes; accepted only so a
    /// form that sends every target field isn't refused for it.
    #[serde(default)]
    pub device_ids: Vec<String>,
    #[serde(default)]
    pub windows_account: Option<String>,
    #[serde(default)]
    pub unix_account: Option<String>,
    #[serde(default)]
    pub create_account: bool,
    #[serde(default)]
    pub enable_account: bool,
    #[serde(default = "default_length")]
    pub password_length: i64,
    #[serde(default = "default_set")]
    pub character_set: PasswordCharacterSet,
    #[serde(default = "default_days")]
    pub rotation_days: i64,
    #[serde(default)]
    pub rotate_after_reveal_hours: Option<i64>,
}

/// A checked [`PolicyInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Valid {
    pub name: String,
    pub enabled: bool,
    pub target: Target,
    pub windows_account: Option<String>,
    pub unix_account: Option<String>,
    pub create_account: bool,
    pub enable_account: bool,
    pub password_length: i64,
    pub character_set: PasswordCharacterSet,
    pub rotation_days: i64,
    pub rotate_after_reveal_hours: Option<i64>,
}

impl Valid {
    /// Whether devices under a policy changed from `before` to this need a
    /// new password: a different account, or one made differently.
    fn changes_devices(&self, before: &Policy) -> bool {
        self.windows_account != before.windows_account
            || self.unix_account != before.unix_account
            || self.create_account != before.create_account
            || self.enable_account != before.enable_account
            || self.password_length != before.password_length
            || self.character_set != before.character_set
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message.into()).with_code("invalid_policy")
}

/// An account name, trimmed; empty for none.
fn account(name: Option<&str>) -> Option<String> {
    name.map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

impl PolicyInput {
    pub fn validate(self) -> Result<Valid, ApiError> {
        let name = self.name.trim().to_owned();
        if name.is_empty()
            || name.chars().count() > MAX_NAME_CHARS
            || name.chars().any(char::is_control)
        {
            return Err(invalid(format!(
                "a policy's name is one line of 1 to {MAX_NAME_CHARS} characters"
            )));
        }
        if !matches!(
            self.target,
            TargetKind::All | TargetKind::Companies | TargetKind::Tags
        ) {
            return Err(invalid(
                "a policy covers every device, chosen companies or chosen tags",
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
        let windows_account = account(self.windows_account.as_deref());
        if let Some(name) = &windows_account
            && !valid_windows_account(name)
        {
            return Err(invalid(
                "a Windows account name is 1 to 20 characters, without \" / \\ [ ] : ; | = , + * ? < > @",
            ));
        }
        let unix_account = account(self.unix_account.as_deref());
        if let Some(name) = &unix_account
            && !valid_unix_account(name)
        {
            return Err(invalid(
                "a macOS and Linux account name is a lowercase letter or _, then up to 31 lowercase letters, digits, _, - or ., and not root",
            ));
        }
        let lengths =
            MIN_LOCAL_ADMIN_PASSWORD_LENGTH as i64..=MAX_LOCAL_ADMIN_PASSWORD_LENGTH as i64;
        if !lengths.contains(&self.password_length) {
            return Err(invalid(format!(
                "a password is {MIN_LOCAL_ADMIN_PASSWORD_LENGTH} to {MAX_LOCAL_ADMIN_PASSWORD_LENGTH} characters long"
            )));
        }
        if !(1..=MAX_ROTATION_DAYS).contains(&self.rotation_days) {
            return Err(invalid(format!(
                "passwords are rotated every 1 to {MAX_ROTATION_DAYS} days"
            )));
        }
        if let Some(hours) = self.rotate_after_reveal_hours
            && !(1..=MAX_ROTATE_AFTER_REVEAL_HOURS).contains(&hours)
        {
            return Err(invalid(format!(
                "a password is rotated 1 to {MAX_ROTATE_AFTER_REVEAL_HOURS} hours after a reveal"
            )));
        }
        Ok(Valid {
            name,
            enabled: self.enabled,
            target,
            windows_account,
            unix_account,
            create_account: self.create_account,
            enable_account: self.enable_account,
            password_length: self.password_length,
            character_set: self.character_set,
            rotation_days: self.rotation_days,
            rotate_after_reveal_hours: self.rotate_after_reveal_hours,
        })
    }
}

fn name_taken() -> ApiError {
    ApiError::conflict("a local admin password policy already has that name")
        .with_code("name_taken")
}

fn taken_meanwhile(error: sqlx::Error) -> ApiError {
    match &error {
        sqlx::Error::Database(database) if database.is_unique_violation() => name_taken(),
        _ => error.into(),
    }
}

async fn check_name_free(
    executor: &mut impl Executor,
    name: &str,
    except: Option<&str>,
) -> Result<(), ApiError> {
    let mut query = Query::select();
    query
        .column(LocalAdminPolicies::Id)
        .from(LocalAdminPolicies::Table)
        .and_where(Expr::col(LocalAdminPolicies::Name).eq(name));
    if let Some(except) = except {
        query.and_where(Expr::col(LocalAdminPolicies::Id).ne(except));
    }
    let taken: Option<(String,)> = executor.fetch_optional(&query).await?;
    match taken {
        Some(_) => Err(name_taken()),
        None => Ok(()),
    }
}

async fn write_target(
    executor: &mut impl Executor,
    id: &str,
    target: &Target,
    replace: bool,
) -> db::Result<()> {
    if replace {
        executor
            .execute(
                &Query::delete()
                    .from_table(LocalAdminPolicyCompanies::Table)
                    .and_where(Expr::col(LocalAdminPolicyCompanies::PolicyId).eq(id))
                    .to_owned(),
            )
            .await?;
        executor
            .execute(
                &Query::delete()
                    .from_table(LocalAdminPolicyTags::Table)
                    .and_where(Expr::col(LocalAdminPolicyTags::PolicyId).eq(id))
                    .to_owned(),
            )
            .await?;
    }
    if !target.company_ids().is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(LocalAdminPolicyCompanies::Table)
            .columns([
                LocalAdminPolicyCompanies::PolicyId,
                LocalAdminPolicyCompanies::CompanyId,
            ]);
        for company_id in target.company_ids() {
            insert.values_panic([id.into(), company_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    if !target.tag_ids().is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(LocalAdminPolicyTags::Table)
            .columns([LocalAdminPolicyTags::PolicyId, LocalAdminPolicyTags::TagId]);
        for tag_id in target.tag_ids() {
            insert.values_panic([id.into(), tag_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    Ok(())
}

/// Adds `policy` last in the order.
pub async fn create(
    executor: &mut impl Executor,
    policy: &Valid,
    user_id: &str,
    now: i64,
) -> Result<Policy, ApiError> {
    check_name_free(executor, &policy.name, None).await?;
    policy.target.check_references(executor).await?;
    let (last,): (Option<i64>,) = executor
        .fetch_one(
            &Query::select()
                .expr(Func::max(Expr::col(LocalAdminPolicies::Position)))
                .from(LocalAdminPolicies::Table)
                .to_owned(),
        )
        .await?;
    let id = new_id();
    executor
        .execute(
            &Query::insert()
                .into_table(LocalAdminPolicies::Table)
                .columns([
                    LocalAdminPolicies::Id,
                    LocalAdminPolicies::Name,
                    LocalAdminPolicies::Position,
                    LocalAdminPolicies::Enabled,
                    LocalAdminPolicies::Target,
                    LocalAdminPolicies::TagMatch,
                    LocalAdminPolicies::WindowsAccount,
                    LocalAdminPolicies::UnixAccount,
                    LocalAdminPolicies::CreateAccount,
                    LocalAdminPolicies::EnableAccount,
                    LocalAdminPolicies::PasswordLength,
                    LocalAdminPolicies::CharacterSet,
                    LocalAdminPolicies::RotationDays,
                    LocalAdminPolicies::RotateAfterRevealHours,
                    LocalAdminPolicies::Revision,
                    LocalAdminPolicies::CreatedAt,
                    LocalAdminPolicies::UpdatedAt,
                    LocalAdminPolicies::UpdatedByUserId,
                ])
                .values_panic([
                    id.as_str().into(),
                    policy.name.as_str().into(),
                    last.map_or(0, |last| last + 1).into(),
                    policy.enabled.into(),
                    policy.target.kind().as_str().into(),
                    policy.target.tag_match().as_str().into(),
                    policy.windows_account.clone().into(),
                    policy.unix_account.clone().into(),
                    policy.create_account.into(),
                    policy.enable_account.into(),
                    policy.password_length.into(),
                    policy.character_set.as_str().into(),
                    policy.rotation_days.into(),
                    policy.rotate_after_reveal_hours.into(),
                    1i64.into(),
                    now.into(),
                    now.into(),
                    user_id.into(),
                ])
                .to_owned(),
        )
        .await
        .map_err(taken_meanwhile)?;
    write_target(executor, &id, &policy.target, false).await?;
    get(executor, &id).await?.ok_or_else(ApiError::internal)
}

/// Replaces `before` with `policy`, keeping its place in the order. A
/// change to what it sets on devices bumps its revision, which rotates the
/// devices it covers.
pub async fn update(
    executor: &mut impl Executor,
    before: &Policy,
    policy: &Valid,
    user_id: &str,
    now: i64,
) -> Result<Policy, ApiError> {
    check_name_free(executor, &policy.name, Some(&before.id)).await?;
    policy.target.check_references(executor).await?;
    let revision = before.revision + i64::from(policy.changes_devices(before));
    executor
        .execute(
            &Query::update()
                .table(LocalAdminPolicies::Table)
                .value(LocalAdminPolicies::Name, policy.name.as_str())
                .value(LocalAdminPolicies::Enabled, policy.enabled)
                .value(LocalAdminPolicies::Target, policy.target.kind().as_str())
                .value(
                    LocalAdminPolicies::TagMatch,
                    policy.target.tag_match().as_str(),
                )
                .value(
                    LocalAdminPolicies::WindowsAccount,
                    policy.windows_account.clone(),
                )
                .value(LocalAdminPolicies::UnixAccount, policy.unix_account.clone())
                .value(LocalAdminPolicies::CreateAccount, policy.create_account)
                .value(LocalAdminPolicies::EnableAccount, policy.enable_account)
                .value(LocalAdminPolicies::PasswordLength, policy.password_length)
                .value(
                    LocalAdminPolicies::CharacterSet,
                    policy.character_set.as_str(),
                )
                .value(LocalAdminPolicies::RotationDays, policy.rotation_days)
                .value(
                    LocalAdminPolicies::RotateAfterRevealHours,
                    policy.rotate_after_reveal_hours,
                )
                .value(LocalAdminPolicies::Revision, revision)
                .value(LocalAdminPolicies::UpdatedAt, now)
                .value(LocalAdminPolicies::UpdatedByUserId, user_id)
                .and_where(Expr::col(LocalAdminPolicies::Id).eq(before.id.as_str()))
                .to_owned(),
        )
        .await
        .map_err(taken_meanwhile)?;
    write_target(executor, &before.id, &policy.target, true).await?;
    get(executor, &before.id)
        .await?
        .ok_or_else(ApiError::internal)
}

/// Deletes the policy `id`. The devices it covered keep their passwords,
/// which are no longer rotated unless another policy covers them.
pub async fn delete(executor: &mut impl Executor, id: &str) -> db::Result<u64> {
    executor
        .execute(
            &Query::delete()
                .from_table(LocalAdminPolicies::Table)
                .and_where(Expr::col(LocalAdminPolicies::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// Puts the policies in the order of `ids`, which must name each of them
/// once.
pub async fn reorder(
    executor: &mut impl Executor,
    ids: &[String],
    now: i64,
) -> Result<(), ApiError> {
    let current = load(executor, None, false).await?;
    let mut given = ids.to_vec();
    given.sort();
    given.dedup();
    let mut existing = current
        .iter()
        .map(|policy| policy.id.clone())
        .collect::<Vec<_>>();
    existing.sort();
    if given.len() != ids.len() || given != existing {
        return Err(
            ApiError::bad_request("the order must name every policy once")
                .with_code("invalid_order"),
        );
    }
    for (position, id) in ids.iter().enumerate() {
        executor
            .execute(
                &Query::update()
                    .table(LocalAdminPolicies::Table)
                    .value(LocalAdminPolicies::Position, position as i64)
                    .value(LocalAdminPolicies::UpdatedAt, now)
                    .and_where(Expr::col(LocalAdminPolicies::Id).eq(id.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(value: serde_json::Value) -> Result<Valid, ApiError> {
        serde_json::from_value::<PolicyInput>(value)
            .unwrap()
            .validate()
    }

    fn policy(id: &str, target: Target, enabled: bool, unix: Option<&str>) -> Policy {
        Policy {
            id: id.into(),
            name: id.into(),
            position: 0,
            enabled,
            target,
            target_names: None,
            windows_account: None,
            unix_account: unix.map(Into::into),
            create_account: false,
            enable_account: false,
            password_length: 20,
            character_set: PasswordCharacterSet::Complex,
            rotation_days: 30,
            rotate_after_reveal_hours: None,
            revision: 1,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn policies_are_checked() {
        let valid = input(serde_json::json!({ "name": " Servers ", "target": "all" })).unwrap();
        assert_eq!(valid.name, "Servers");
        assert_eq!(valid.password_length, DEFAULT_PASSWORD_LENGTH);
        assert_eq!(valid.windows_account, None);
        assert!(
            input(serde_json::json!({ "name": "x", "target": "all", "windows_account": "  " }))
                .unwrap()
                .windows_account
                .is_none()
        );
        for bad in [
            serde_json::json!({ "name": "", "target": "all" }),
            serde_json::json!({ "name": "x", "target": "devices", "device_ids": [] }),
            serde_json::json!({ "name": "x", "target": "companies" }),
            serde_json::json!({ "name": "x", "target": "all", "password_length": 13 }),
            serde_json::json!({ "name": "x", "target": "all", "password_length": 65 }),
            serde_json::json!({ "name": "x", "target": "all", "rotation_days": 0 }),
            serde_json::json!({ "name": "x", "target": "all", "rotate_after_reveal_hours": 0 }),
            serde_json::json!({ "name": "x", "target": "all", "windows_account": "a\\b" }),
            serde_json::json!({ "name": "x", "target": "all", "unix_account": "-o" }),
            serde_json::json!({ "name": "x", "target": "all", "unix_account": "root" }),
        ] {
            assert_eq!(
                input(bad.clone()).unwrap_err().code(),
                Some("invalid_policy"),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_changes_to_what_devices_get_bump_the_revision() {
        let before = policy("p", Target::All, true, None);
        let same = input(serde_json::json!({ "name": "renamed", "target": "all", "rotation_days": 7, "rotate_after_reveal_hours": 4 })).unwrap();
        assert!(!same.changes_devices(&before));
        let longer =
            input(serde_json::json!({ "name": "p", "target": "all", "password_length": 30 }))
                .unwrap();
        assert!(longer.changes_devices(&before));
        let renamed_account = input(
            serde_json::json!({ "name": "p", "target": "all", "windows_account": "LocalIT" }),
        )
        .unwrap();
        assert!(renamed_account.changes_devices(&before));
    }

    #[test]
    fn a_device_takes_the_first_enabled_policy_that_covers_it() {
        let tagged = Target::Tags {
            ids: vec!["servers".into()],
            matching: TagMatch::Any,
        };
        let policies = [
            policy("off", Target::All, false, None),
            policy("servers", tagged, true, Some("meshadmin")),
            policy("everyone", Target::All, true, None),
        ];
        let server = targets::Device {
            id: "d".into(),
            company_id: None,
            tag_ids: vec!["servers".into()],
        };
        let laptop = targets::Device {
            id: "e".into(),
            company_id: None,
            tag_ids: vec![],
        };
        match resolve(&policies, &server, DevicePlatform::Linux) {
            Management::Managed(policy, LocalAdminAccount::Named { name }) => {
                assert_eq!(policy.id, "servers");
                assert_eq!(name, "meshadmin");
            }
            other => panic!("{other:?}"),
        }
        match resolve(&policies, &laptop, DevicePlatform::Windows) {
            Management::Managed(policy, LocalAdminAccount::BuiltinAdministrator) => {
                assert_eq!(policy.id, "everyone");
            }
            other => panic!("{other:?}"),
        }
        // The first policy covering it has no macOS or Linux account, so
        // none is managed: a later policy doesn't step in.
        assert!(matches!(
            resolve(&policies, &laptop, DevicePlatform::Macos),
            Management::NoAccount(policy) if policy.id == "everyone"
        ));
        assert_eq!(
            resolve(&policies[..1], &laptop, DevicePlatform::Windows),
            Management::NoPolicy
        );
    }
}
