//! What the tray shows, for each company: one default, and settings of a
//! company's own, which replace all of it.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    MAX_TRAY_LINK_LABEL_CHARS, MAX_TRAY_LINK_URL_BYTES, MAX_TRAY_LINKS, TrayLink,
};
use sea_query::{Expr, ExprTrait, OnConflict, Query};
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        self, Executor,
        tables::{Companies, NotificationChannels, TraySettings as Table, TraySettingsChannels},
    },
    http::ApiError,
    users::new_id,
};

/// The ID of the settings for companies without their own.
const DEFAULT: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TraySettings {
    /// `None` for the default.
    pub company_id: Option<String>,
    pub help_requests: bool,
    pub screenshots: bool,
    pub show_device: bool,
    pub links: Vec<TrayLink>,
    /// The notification channels that hear of a new help request.
    pub channel_ids: Vec<String>,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    company_id: Option<String>,
    help_requests: bool,
    screenshots: bool,
    show_device: bool,
    links: String,
    updated_at: i64,
}

/// The settings that apply to a device in `company_id`.
pub fn for_company<'a>(settings: &'a [TraySettings], company_id: Option<&str>) -> &'a TraySettings {
    settings
        .iter()
        .find(|settings| company_id.is_some() && settings.company_id.as_deref() == company_id)
        .unwrap_or(&settings[0])
}

/// The default, first, then companies' own.
pub async fn load(executor: &mut impl Executor) -> db::Result<Vec<TraySettings>> {
    let rows: Vec<Row> = executor
        .fetch_all(
            &Query::select()
                .columns([
                    Table::Id,
                    Table::CompanyId,
                    Table::HelpRequests,
                    Table::Screenshots,
                    Table::ShowDevice,
                    Table::Links,
                    Table::UpdatedAt,
                ])
                .from(Table::Table)
                .to_owned(),
        )
        .await?;
    let mut channels: HashMap<String, Vec<String>> = HashMap::new();
    for (settings_id, channel_id) in executor
        .fetch_all::<(String, String), _>(
            &Query::select()
                .columns([
                    TraySettingsChannels::SettingsId,
                    TraySettingsChannels::ChannelId,
                ])
                .from(TraySettingsChannels::Table)
                .to_owned(),
        )
        .await?
    {
        channels.entry(settings_id).or_default().push(channel_id);
    }
    let mut settings = rows
        .into_iter()
        .map(|row| {
            let mut channel_ids = channels.remove(&row.id).unwrap_or_default();
            channel_ids.sort();
            TraySettings {
                company_id: row.company_id,
                help_requests: row.help_requests,
                screenshots: row.screenshots,
                show_device: row.show_device,
                links: serde_json::from_str(&row.links).unwrap_or_else(|error| {
                    tracing::error!(settings_id = row.id, %error, "stored tray links don't parse");
                    Vec::new()
                }),
                channel_ids,
                updated_at: row.updated_at,
            }
        })
        .collect::<Vec<_>>();
    settings.sort_by(|a, b| a.company_id.cmp(&b.company_id));
    if settings
        .first()
        .is_none_or(|settings| settings.company_id.is_some())
    {
        // The migration adds the default and nothing deletes it.
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(settings)
}

/// Settings as a request sends them.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub help_requests: bool,
    pub screenshots: bool,
    pub show_device: bool,
    #[serde(default)]
    pub links: Vec<TrayLink>,
    #[serde(default)]
    pub channel_ids: Vec<String>,
}

impl Input {
    pub fn validate(mut self) -> Result<Self, ApiError> {
        let invalid = |message: String| ApiError::bad_request(message).with_code("invalid_tray");
        if self.links.len() > MAX_TRAY_LINKS {
            return Err(invalid(format!(
                "a tray shows at most {MAX_TRAY_LINKS} links"
            )));
        }
        for link in &mut self.links {
            link.label = link.label.trim().to_owned();
            link.url = link.url.trim().to_owned();
            if !meshrmm_protocol_types::valid_label(&link.label, MAX_TRAY_LINK_LABEL_CHARS) {
                return Err(invalid(format!(
                    "a link's label is one line of 1 to {MAX_TRAY_LINK_LABEL_CHARS} characters"
                )));
            }
            if !meshrmm_protocol_types::valid_tray_url(&link.url) {
                return Err(invalid(format!(
                    "\u{201c}{}\u{201d} needs an address that starts with https://, http://, mailto: or tel:, has no spaces and is at most {MAX_TRAY_LINK_URL_BYTES} bytes",
                    link.label
                )));
            }
        }
        for id in &self.channel_ids {
            crate::agents::parse_id(id, "notification channel")?;
        }
        self.channel_ids.sort();
        self.channel_ids.dedup();
        Ok(self)
    }
}

/// Saves the default, or a company's own settings.
pub async fn save(
    executor: &mut impl Executor,
    company_id: Option<&str>,
    input: &Input,
    user_id: &str,
    now: i64,
) -> Result<(), ApiError> {
    if let Some(company_id) = company_id {
        let found: Option<(String,)> = executor
            .fetch_optional(
                &Query::select()
                    .column(Companies::Id)
                    .from(Companies::Table)
                    .and_where(Expr::col(Companies::Id).eq(company_id))
                    .to_owned(),
            )
            .await?;
        if found.is_none() {
            return Err(crate::access::company_not_found());
        }
    }
    if !input.channel_ids.is_empty() {
        let found: Vec<(String,)> = executor
            .fetch_all(
                &Query::select()
                    .column(NotificationChannels::Id)
                    .from(NotificationChannels::Table)
                    .and_where(Expr::col(NotificationChannels::Id).is_in(input.channel_ids.clone()))
                    .to_owned(),
            )
            .await?;
        if found.len() != input.channel_ids.len() {
            return Err(ApiError::not_found(
                "a chosen notification channel no longer exists",
            ));
        }
    }
    let existing: Option<(String,)> = match company_id {
        None => Some((DEFAULT.to_owned(),)),
        Some(company_id) => {
            executor
                .fetch_optional(
                    &Query::select()
                        .column(Table::Id)
                        .from(Table::Table)
                        .and_where(Expr::col(Table::CompanyId).eq(company_id))
                        .to_owned(),
                )
                .await?
        }
    };
    let id = existing.map_or_else(new_id, |(id,)| id);
    let links = serde_json::to_string(&input.links).expect("links serialize");
    executor
        .execute(
            &Query::insert()
                .into_table(Table::Table)
                .columns([
                    Table::Id,
                    Table::CompanyId,
                    Table::HelpRequests,
                    Table::Screenshots,
                    Table::ShowDevice,
                    Table::Links,
                    Table::UpdatedAt,
                    Table::UpdatedByUserId,
                ])
                .values_panic([
                    id.as_str().into(),
                    company_id.into(),
                    input.help_requests.into(),
                    input.screenshots.into(),
                    input.show_device.into(),
                    links.into(),
                    now.into(),
                    user_id.into(),
                ])
                .on_conflict(
                    OnConflict::column(Table::Id)
                        .update_columns([
                            Table::HelpRequests,
                            Table::Screenshots,
                            Table::ShowDevice,
                            Table::Links,
                            Table::UpdatedAt,
                            Table::UpdatedByUserId,
                        ])
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    executor
        .execute(
            &Query::delete()
                .from_table(TraySettingsChannels::Table)
                .and_where(Expr::col(TraySettingsChannels::SettingsId).eq(id.as_str()))
                .to_owned(),
        )
        .await?;
    if !input.channel_ids.is_empty() {
        let mut insert = Query::insert();
        insert.into_table(TraySettingsChannels::Table).columns([
            TraySettingsChannels::SettingsId,
            TraySettingsChannels::ChannelId,
        ]);
        for channel_id in &input.channel_ids {
            insert.values_panic([id.as_str().into(), channel_id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    Ok(())
}

/// Deletes a company's own settings, so that the default applies. Returns
/// whether it had any.
pub async fn reset(executor: &mut impl Executor, company_id: &str) -> db::Result<bool> {
    Ok(executor
        .execute(
            &Query::delete()
                .from_table(Table::Table)
                .and_where(Expr::col(Table::CompanyId).eq(company_id))
                .to_owned(),
        )
        .await?
        > 0)
}
