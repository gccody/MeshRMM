//! Update rules: the updates that are never installed on the devices in a
//! rule's scope, and those that policies which wait install at once. A
//! device's pending updates keep whether a rule blocks them, so the fleet is
//! counted without its rules; [`reapply`] brings that up to date when the
//! rules or what they cover change. See docs/patch-management.md.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    MAX_UPDATE_RULES, PendingUpdate, UpdateApproval, UpdateBlock, UpdateHolds, UpdateManager,
    UpdateMatch, UpdateVersion,
};
use sea_query::{Expr, ExprTrait, Func, Order, Query};
use serde::{Deserialize, Serialize};

use super::store;
use crate::{
    db::{
        self, Executor,
        tables::{UpdateRuleCompanies, UpdateRuleTags, UpdateRules, Users},
    },
    http::{ApiError, AppState},
    targets::{self, Choice, TagMatch, Target, TargetKind},
    users::new_id,
};

pub const MAX_NOTE_CHARS: usize = 500;
/// Devices whose pending updates are read at once when rules are reapplied.
const DEVICE_CHUNK: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Never installed, but by a technician who chooses to.
    Block,
    /// Installed at once by policies that wait for updates to be out for a
    /// while. A blocked update stays blocked.
    Approve,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Approve => "approve",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "block" => Some(Self::Block),
            "approve" => Some(Self::Approve),
            _ => None,
        }
    }
}

/// How a rule's pattern is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    Kb,
    Package,
    Update,
}

impl MatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kb => "kb",
            Self::Package => "package",
            Self::Update => "update",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "kb" => Some(Self::Kb),
            "package" => Some(Self::Package),
            "update" => Some(Self::Update),
            _ => None,
        }
    }

    fn matching(self, pattern: String, version: Option<String>) -> UpdateMatch {
        match self {
            Self::Kb => UpdateMatch::Kb { kb: pattern },
            Self::Package => UpdateMatch::Package {
                package: pattern,
                version,
            },
            Self::Update => UpdateMatch::Update { update: pattern },
        }
    }
}

/// A rule's kind, pattern and version, as stored and as the API has them.
fn parts(matching: &UpdateMatch) -> (MatchKind, &str, Option<&str>) {
    match matching {
        UpdateMatch::Kb { kb } => (MatchKind::Kb, kb, None),
        UpdateMatch::Package { package, version } => {
            (MatchKind::Package, package, version.as_deref())
        }
        UpdateMatch::Update { update } => (MatchKind::Update, update, None),
    }
}

/// A rule as the website and the API see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rule {
    pub id: String,
    pub action: Action,
    #[serde(rename = "match")]
    pub kind: MatchKind,
    pub pattern: String,
    /// For a package; `None` for every version.
    pub version: Option<String>,
    /// Why; empty for none.
    pub note: String,
    #[serde(flatten)]
    pub target: Target,
    /// The companies' or tags' names in words; `None` for every device.
    pub target_names: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Who last saved it; `None` once they are removed.
    pub updated_by: Option<String>,
}

impl Rule {
    pub fn matching(&self) -> UpdateMatch {
        self.kind
            .matching(self.pattern.clone(), self.version.clone())
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    action: String,
    match_kind: String,
    pattern: String,
    pattern_version: Option<String>,
    note: String,
    target: String,
    tag_match: String,
    created_at: i64,
    updated_at: i64,
    updated_by: Option<String>,
}

fn grouped(pairs: Vec<(String, String)>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (rule_id, other) in pairs {
        map.entry(rule_id).or_default().push(other);
    }
    for values in map.values_mut() {
        values.sort();
    }
    map
}

/// Every rule, oldest first, or only `id`'s. `names` fills in
/// [`Rule::target_names`], which only the website needs.
pub async fn load(
    executor: &mut impl Executor,
    id: Option<&str>,
    names: bool,
) -> db::Result<Vec<Rule>> {
    let mut select = Query::select();
    select
        .columns(
            [
                UpdateRules::Id,
                UpdateRules::Action,
                UpdateRules::MatchKind,
                UpdateRules::Pattern,
                UpdateRules::PatternVersion,
                UpdateRules::Note,
                UpdateRules::Target,
                UpdateRules::TagMatch,
                UpdateRules::CreatedAt,
                UpdateRules::UpdatedAt,
            ]
            .map(|column| (UpdateRules::Table, column)),
        )
        .expr_as(
            Expr::cust("COALESCE(NULLIF(users.display_name, ''), users.email)"),
            "updated_by",
        )
        .from(UpdateRules::Table)
        .left_join(
            Users::Table,
            Expr::col((Users::Table, Users::Id))
                .equals((UpdateRules::Table, UpdateRules::UpdatedByUserId)),
        )
        .order_by((UpdateRules::Table, UpdateRules::CreatedAt), Order::Asc)
        .order_by((UpdateRules::Table, UpdateRules::Id), Order::Asc);
    let mut companies = Query::select();
    companies
        .columns([UpdateRuleCompanies::RuleId, UpdateRuleCompanies::CompanyId])
        .from(UpdateRuleCompanies::Table);
    let mut tags = Query::select();
    tags.columns([UpdateRuleTags::RuleId, UpdateRuleTags::TagId])
        .from(UpdateRuleTags::Table);
    if let Some(id) = id {
        select.and_where(Expr::col((UpdateRules::Table, UpdateRules::Id)).eq(id));
        companies.and_where(Expr::col(UpdateRuleCompanies::RuleId).eq(id));
        tags.and_where(Expr::col(UpdateRuleTags::RuleId).eq(id));
    }
    let rows: Vec<Row> = executor.fetch_all(&select).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let companies = grouped(executor.fetch_all(&companies).await?);
    let tags = grouped(executor.fetch_all(&tags).await?);
    let mut rules = Vec::with_capacity(rows.len());
    for row in rows {
        let choice = Choice {
            company_ids: companies.get(&row.id).cloned().unwrap_or_default(),
            tag_ids: tags.get(&row.id).cloned().unwrap_or_default(),
            ..Choice::default()
        };
        let (Some(action), Some(kind), Some(target)) = (
            Action::parse(&row.action),
            MatchKind::parse(&row.match_kind),
            Target::from_stored(&row.target, &row.tag_match, choice),
        ) else {
            tracing::error!(rule_id = row.id, "an update rule has unknown values");
            continue;
        };
        let target_names = if names {
            target.names(executor).await?
        } else {
            None
        };
        rules.push(Rule {
            id: row.id,
            action,
            kind,
            pattern: row.pattern,
            version: row.pattern_version,
            note: row.note,
            target,
            target_names,
            created_at: row.created_at,
            updated_at: row.updated_at,
            updated_by: row.updated_by,
        });
    }
    Ok(rules)
}

/// The rule `id`, if there is one.
pub async fn get(executor: &mut impl Executor, id: &str) -> db::Result<Option<Rule>> {
    Ok(load(executor, Some(id), true).await?.into_iter().next())
}

/// A rule as a request sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    pub action: Action,
    #[serde(rename = "match")]
    pub kind: MatchKind,
    pub pattern: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub note: String,
    pub target: TargetKind,
    #[serde(default)]
    pub company_ids: Vec<String>,
    #[serde(default)]
    pub tag_ids: Vec<String>,
    #[serde(default)]
    pub tag_match: TagMatch,
}

/// A checked [`RuleInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Valid {
    action: Action,
    matching: UpdateMatch,
    note: String,
    target: Target,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message.into()).with_code("invalid_rule")
}

impl RuleInput {
    pub fn validate(self) -> Result<Valid, ApiError> {
        if self.kind != MatchKind::Package
            && self
                .version
                .as_deref()
                .is_some_and(|version| !version.trim().is_empty())
        {
            return Err(invalid("only a rule for a package takes a version"));
        }
        let matching = self
            .kind
            .matching(self.pattern, self.version)
            .validated()
            .map_err(|problem| invalid(format!("the rule {problem}")))?;
        // It is shown on the device, by the Agent too, on one line.
        let note = self
            .note
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace(char::is_control, "");
        if note.chars().count() > MAX_NOTE_CHARS {
            return Err(invalid(format!(
                "a note is at most {MAX_NOTE_CHARS} characters"
            )));
        }
        if !matches!(
            self.target,
            TargetKind::All | TargetKind::Companies | TargetKind::Tags
        ) {
            return Err(invalid(
                "a rule covers every device, chosen companies or chosen tags",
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
        Ok(Valid {
            action: self.action,
            matching,
            note,
            target,
        })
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
                    .from_table(UpdateRuleCompanies::Table)
                    .and_where(Expr::col(UpdateRuleCompanies::RuleId).eq(id))
                    .to_owned(),
            )
            .await?;
        executor
            .execute(
                &Query::delete()
                    .from_table(UpdateRuleTags::Table)
                    .and_where(Expr::col(UpdateRuleTags::RuleId).eq(id))
                    .to_owned(),
            )
            .await?;
    }
    if !target.company_ids().is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(UpdateRuleCompanies::Table)
            .columns([UpdateRuleCompanies::RuleId, UpdateRuleCompanies::CompanyId]);
        for company_id in target.company_ids() {
            insert.values_panic([id.into(), company_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    if !target.tag_ids().is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(UpdateRuleTags::Table)
            .columns([UpdateRuleTags::RuleId, UpdateRuleTags::TagId]);
        for tag_id in target.tag_ids() {
            insert.values_panic([id.into(), tag_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    Ok(())
}

pub async fn create(
    executor: &mut impl Executor,
    rule: &Valid,
    user_id: &str,
    now: i64,
) -> Result<Rule, ApiError> {
    rule.target.check_references(executor).await?;
    let (count,): (i64,) = executor
        .fetch_one(
            &Query::select()
                .expr(Func::count(Expr::col(UpdateRules::Id)))
                .from(UpdateRules::Table)
                .to_owned(),
        )
        .await?;
    if count >= MAX_UPDATE_RULES as i64 {
        return Err(ApiError::conflict(format!(
            "there can be at most {MAX_UPDATE_RULES} update rules; delete one first"
        ))
        .with_code("too_many_rules"));
    }
    let id = new_id();
    let (kind, pattern, version) = parts(&rule.matching);
    executor
        .execute(
            &Query::insert()
                .into_table(UpdateRules::Table)
                .columns([
                    UpdateRules::Id,
                    UpdateRules::Action,
                    UpdateRules::MatchKind,
                    UpdateRules::Pattern,
                    UpdateRules::PatternVersion,
                    UpdateRules::Note,
                    UpdateRules::Target,
                    UpdateRules::TagMatch,
                    UpdateRules::CreatedAt,
                    UpdateRules::UpdatedAt,
                    UpdateRules::UpdatedByUserId,
                ])
                .values_panic([
                    id.as_str().into(),
                    rule.action.as_str().into(),
                    kind.as_str().into(),
                    pattern.into(),
                    version.into(),
                    rule.note.as_str().into(),
                    rule.target.kind().as_str().into(),
                    rule.target.tag_match().as_str().into(),
                    now.into(),
                    now.into(),
                    user_id.into(),
                ])
                .to_owned(),
        )
        .await?;
    write_target(executor, &id, &rule.target, false).await?;
    get(executor, &id).await?.ok_or_else(ApiError::internal)
}

/// Replaces the rule `id` with `rule`, keeping its place among the rules.
pub async fn update(
    executor: &mut impl Executor,
    id: &str,
    rule: &Valid,
    user_id: &str,
    now: i64,
) -> Result<Rule, ApiError> {
    rule.target.check_references(executor).await?;
    let (kind, pattern, version) = parts(&rule.matching);
    executor
        .execute(
            &Query::update()
                .table(UpdateRules::Table)
                .value(UpdateRules::Action, rule.action.as_str())
                .value(UpdateRules::MatchKind, kind.as_str())
                .value(UpdateRules::Pattern, pattern)
                .value(UpdateRules::PatternVersion, version)
                .value(UpdateRules::Note, rule.note.as_str())
                .value(UpdateRules::Target, rule.target.kind().as_str())
                .value(UpdateRules::TagMatch, rule.target.tag_match().as_str())
                .value(UpdateRules::UpdatedAt, now)
                .value(UpdateRules::UpdatedByUserId, user_id)
                .and_where(Expr::col(UpdateRules::Id).eq(id))
                .to_owned(),
        )
        .await?;
    write_target(executor, id, &rule.target, true).await?;
    get(executor, id).await?.ok_or_else(ApiError::internal)
}

pub async fn delete(executor: &mut impl Executor, id: &str) -> db::Result<u64> {
    executor
        .execute(
            &Query::delete()
                .from_table(UpdateRules::Table)
                .and_where(Expr::col(UpdateRules::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// The rules that cover one device, ready to match updates against. The
/// oldest rule that matches an update is the one shown for it.
#[derive(Debug, Clone, Default)]
pub struct DeviceRules {
    blocks: Vec<(String, UpdateBlock)>,
    approved: Vec<UpdateMatch>,
}

impl DeviceRules {
    pub fn new(rules: &[Rule], device: &targets::Device) -> Self {
        let mut covering = Self::default();
        for rule in rules.iter().filter(|rule| rule.target.covers(device)) {
            match rule.action {
                Action::Block => covering.blocks.push((
                    rule.id.clone(),
                    UpdateBlock {
                        matching: rule.matching(),
                        note: rule.note.clone(),
                    },
                )),
                Action::Approve => covering.approved.push(rule.matching()),
            }
        }
        covering
    }

    /// The rules that cover the device now; none for one that isn't
    /// enrolled.
    pub async fn load(executor: &mut impl Executor, device_id: &str) -> db::Result<Self> {
        let rules = load(executor, None, false).await?;
        if rules.is_empty() {
            return Ok(Self::default());
        }
        Ok(targets::device(executor, device_id)
            .await?
            .map(|device| Self::new(&rules, &device))
            .unwrap_or_default())
    }

    /// The rule that blocks `update`, by its ID, if one does.
    pub fn block(
        &self,
        manager: Option<UpdateManager>,
        update: &PendingUpdate,
    ) -> Option<&(String, UpdateBlock)> {
        let manager = manager?;
        self.blocks
            .iter()
            .find(|(_, block)| block.matching.matches(manager, update))
    }

    /// Whether `update` is approved early.
    pub fn approved(&self, manager: Option<UpdateManager>, update: &PendingUpdate) -> bool {
        manager.is_some_and(|manager| {
            self.approved
                .iter()
                .any(|approved| approved.matches(manager, update))
        })
    }
}

/// How long an install waits for updates to have been out: a policy's
/// setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wait {
    pub days: u32,
    /// For security and critical updates.
    pub security_days: u32,
}

/// What an install on the device leaves alone at `now`: what its rules
/// block and, unless `wait` is none, what hasn't been out for long enough.
pub async fn holds(
    executor: &mut impl Executor,
    device_id: &str,
    wait: Wait,
    include_blocked: bool,
    now: i64,
) -> db::Result<UpdateHolds> {
    let rules = DeviceRules::load(executor, device_id).await?;
    let approval = if wait == Wait::default() {
        None
    } else {
        let mut approval = UpdateApproval {
            security_days: wait.security_days,
            days: wait.days,
            now_unix_ms: now,
            ready: Vec::new(),
            approved: rules.approved,
        };
        approval.ready = store::available(executor, device_id, now)
            .await?
            .into_iter()
            .filter(|(update, available_at)| approval.is_ready(update.category, *available_at))
            .map(|(update, _)| UpdateVersion {
                id: update.id,
                version: update.version,
            })
            .collect();
        Some(approval)
    };
    Ok(UpdateHolds {
        blocks: rules.blocks.into_iter().map(|(_, block)| block).collect(),
        include_blocked,
        approval,
    })
}

/// Marks the pending updates the rules block now, and only those, on the
/// `only` devices or on every device, and tells the website and the alert
/// rules about the devices that changed. Called once a change to the rules
/// or to what they cover is committed; it finishes even when its caller
/// goes away.
pub async fn reapply(state: &AppState, only: Option<Vec<String>>) {
    let state = state.clone();
    let task = tokio::spawn(async move {
        match reapply_now(&state, only.as_deref()).await {
            Ok(0) => {}
            Ok(changed) => tracing::info!(changed, "reapplied the update rules"),
            Err(error) => {
                tracing::error!(
                    error = format!("{error:#}"),
                    "could not reapply the update rules"
                );
            }
        }
    });
    let _ = task.await;
}

/// [`reapply`], returning how many devices changed.
pub async fn reapply_now(state: &AppState, only: Option<&[String]>) -> anyhow::Result<usize> {
    let ids = match only {
        Some(ids) => ids.to_vec(),
        None => store::devices_with_pending(&mut &state.database).await?,
    };
    let mut changed = 0;
    for chunk in ids.chunks(DEVICE_CHUNK) {
        // Most devices don't change, so find those that do before writing.
        let stale = store::outdated_blocks(&mut &state.database, chunk).await?;
        for device_id in stale {
            if store::mark_blocked(&state.database, &device_id).await? {
                changed += 1;
                super::publish_device(state, &device_id).await;
                state.alerts.device_reported(&device_id);
            }
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(value: serde_json::Value) -> Result<Valid, ApiError> {
        serde_json::from_value::<RuleInput>(value)
            .unwrap()
            .validate()
    }

    #[test]
    fn rules_are_checked() {
        let valid = input(serde_json::json!({
            "action": "block", "match": "kb", "pattern": " kb5034441",
            "note": " Breaks\n the VPN ", "target": "all",
        }))
        .unwrap();
        assert_eq!(valid.matching.label(), "KB5034441");
        assert_eq!(valid.note, "Breaks the VPN");
        for bad in [
            serde_json::json!({ "action": "block", "match": "kb", "pattern": "x", "target": "all" }),
            serde_json::json!({ "action": "block", "match": "package", "pattern": "a b", "target": "all" }),
            serde_json::json!({ "action": "block", "match": "kb", "pattern": "KB5034441", "version": "1", "target": "all" }),
            serde_json::json!({ "action": "block", "match": "kb", "pattern": "KB5034441", "target": "devices" }),
            serde_json::json!({ "action": "block", "match": "kb", "pattern": "KB5034441", "target": "tags" }),
            serde_json::json!({ "action": "approve", "match": "kb", "pattern": "KB5034441", "target": "all", "note": "x".repeat(501) }),
        ] {
            assert_eq!(
                input(bad.clone()).unwrap_err().code(),
                Some("invalid_rule"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_device_takes_the_rules_that_cover_it() {
        let rule = |id: &str, action, pattern: &str, target| Rule {
            id: id.into(),
            action,
            kind: MatchKind::Package,
            pattern: pattern.into(),
            version: None,
            note: String::new(),
            target,
            target_names: None,
            created_at: 0,
            updated_at: 0,
            updated_by: None,
        };
        let rules = [
            rule(
                "acme",
                Action::Block,
                "openssl",
                Target::Companies(vec!["acme".into()]),
            ),
            rule("all", Action::Block, "openssl*", Target::All),
            rule("early", Action::Approve, "curl", Target::All),
        ];
        let update = |id: &str| PendingUpdate {
            id: id.into(),
            title: id.into(),
            kb: None,
            version: None,
            current_version: None,
            category: meshrmm_protocol_types::UpdateCategory::Other,
            severity: None,
            size_bytes: None,
            reboot_required: false,
            released_at_unix_ms: None,
            source: None,
            packages: Vec::new(),
        };
        let device = |company: Option<&str>| targets::Device {
            id: "d".into(),
            company_id: company.map(Into::into),
            tag_ids: Vec::new(),
        };
        let apt = Some(UpdateManager::Apt);
        let acme = DeviceRules::new(&rules, &device(Some("acme")));
        assert_eq!(acme.block(apt, &update("openssl")).unwrap().0, "acme");
        let other = DeviceRules::new(&rules, &device(None));
        assert_eq!(other.block(apt, &update("openssl")).unwrap().0, "all");
        assert!(other.block(apt, &update("curl")).is_none());
        assert!(other.approved(apt, &update("curl")));
        assert!(!other.approved(apt, &update("openssl")));
        // Nothing is matched on a device whose manager isn't known.
        assert!(other.block(None, &update("openssl")).is_none());
    }
}
