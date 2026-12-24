//! Whether a job may still start on a device. A part can start long after
//! its job was made: a waiting device connects within a week, and a queued
//! one takes its turn. So the dispatcher checks again what was checked when
//! the job was made, and a part that fails is missed with the reason:
//!
//! - who started the job, or the user whose access its policy runs with,
//!   still exists and isn't disabled, and still has the job's permissions
//!   for the device's company ([`reached`]). A job started with an API token
//!   also needs that token to still work and allow it;
//! - the device is still in the company it was in when the job was made
//!   ([`companies`]), read in the transaction that starts the part. What the
//!   job sends, such as a company's secret custom fields, is then never
//!   another company's.
use std::collections::HashMap;

use sea_query::{Expr, ExprTrait, LockType, Order, Query};

use super::jobs::{self, Kind};
use crate::{
    access::CompanySet,
    api_tokens,
    db::{
        self,
        tables::{Agents, JobDevices},
    },
    http::AppState,
    rbac::Permission,
};

pub(super) const MOVED: &str = "The device changed company after the job was made";

/// Who a job runs for, and what it needs.
#[derive(Debug, Clone, Copy)]
pub(super) struct Starter<'a> {
    pub user_id: &'a str,
    /// The API token it was started with.
    pub api_token_id: Option<&'a str>,
    /// Whether a policy started it, which reaches every company or none.
    pub policy: bool,
    pub kind: Kind,
    /// Whether it puts its devices in maintenance while they install.
    pub maintenance: bool,
    /// Whether its target was wide, such as whole companies.
    pub wide: bool,
}

impl Starter<'_> {
    fn who(&self) -> &'static str {
        if self.policy {
            "The user whose access the policy ran with"
        } else {
            "The user who started it"
        }
    }

    /// Why a part on a device the job no longer reaches is missed.
    pub fn out_of_reach(&self) -> String {
        format!(
            "{} no longer has {} for the device",
            self.who(),
            self.permissions(&[])
        )
    }

    /// The `extra` permissions and those the job needs, in words.
    fn permissions(&self, extra: &[Permission]) -> String {
        let names = extra
            .iter()
            .copied()
            .chain(jobs::needed(self.kind, self.maintenance, self.wide))
            .map(|permission| permission.to_string())
            .collect::<Vec<_>>();
        match names.as_slice() {
            [name] => format!("the {name} permission"),
            names => format!("all of the permissions it needs ({})", names.join(", ")),
        }
    }
}

/// The companies whose devices the job may start on now, or why it may
/// start on none.
pub(super) async fn reached(
    state: &AppState,
    starter: Starter<'_>,
    now: i64,
) -> db::Result<Result<CompanySet, String>> {
    let mut database = &state.database;
    let Some(account) = state
        .accounts
        .get(database, starter.user_id)
        .await?
        .filter(|account| !account.user.disabled)
    else {
        return Ok(Err(format!("{} was disabled or removed", starter.who())));
    };
    let mut access = account.access.clone();
    if let Some(id) = starter.api_token_id {
        let enabled = state.settings.get(database).await?.api_tokens_enabled;
        let token = api_tokens::by_id(&mut database, id)
            .await?
            .filter(|token| enabled && token.user.id == starter.user_id && !token.expired(now));
        let Some(token) = token else {
            return Ok(Err(
                "The API token it was started with was revoked, expired or turned off".to_owned(),
            ));
        };
        if let Some(scope) = &token.permissions {
            access = access.limited_to(scope);
        }
    }
    let within = jobs::reach(&access, starter.kind, starter.maintenance, starter.wide);
    if starter.policy && !(within.is_all() && access.everywhere(Permission::AutomationManage)) {
        return Ok(Err(format!(
            "{} no longer has {} in every company",
            starter.who(),
            starter.permissions(&[Permission::AutomationManage])
        )));
    }
    Ok(Ok(within))
}

/// Where a device was when its job was made, and where it is now.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct Company {
    device_id: String,
    planned: Option<String>,
    current: Option<String>,
}

impl Company {
    /// Why the part may not start on the device, whose job reaches `within`.
    pub fn refused(&self, starter: &Starter<'_>, within: &CompanySet) -> Option<String> {
        if self.current != self.planned {
            Some(MOVED.to_owned())
        } else if !within.covers(self.current.as_deref()) {
            Some(starter.out_of_reach())
        } else {
            None
        }
    }
}

/// The companies of the job's `devices` that are still enrolled, by device,
/// held as they are until the transaction ends, so none moves between this
/// and what is read for it next.
pub(super) async fn companies(
    transaction: &mut db::Transaction,
    job_id: &str,
    devices: &[String],
) -> db::Result<HashMap<String, Company>> {
    let rows: Vec<Company> = transaction
        .fetch_all(
            &Query::select()
                .column((JobDevices::Table, JobDevices::DeviceId))
                .expr_as(
                    Expr::col((JobDevices::Table, JobDevices::CompanyId)),
                    "planned",
                )
                .expr_as(Expr::col((Agents::Table, Agents::CompanyId)), "current")
                .from(JobDevices::Table)
                .inner_join(
                    Agents::Table,
                    Expr::col((Agents::Table, Agents::Id))
                        .equals((JobDevices::Table, JobDevices::DeviceId)),
                )
                .and_where(Expr::col((JobDevices::Table, JobDevices::JobId)).eq(job_id))
                .and_where(
                    Expr::col((JobDevices::Table, JobDevices::DeviceId))
                        .is_in(devices.iter().cloned()),
                )
                .order_by((Agents::Table, Agents::Id), Order::Asc)
                .lock_with_tables(LockType::Share, [Agents::Table])
                .to_owned(),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.device_id.clone(), row))
        .collect())
}
