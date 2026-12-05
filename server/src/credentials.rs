//! Credential passthrough: usernames and passwords kept for companies and
//! devices, which technicians fill into Windows sign-in and User Account
//! Control prompts during remote sessions without seeing the passwords. See
//! docs/credential-passthrough.md.
//!
//! A company's credentials are offered on each of its devices, a device's
//! own on it alone, before its company's. Passwords are sealed with the
//! instance key, bound to the credential's ID, and opened only to send one
//! to an Agent for a fill ([`open_password`]); nothing here returns one
//! otherwise.
use meshrmm_protocol_types::{
    CredentialOwner, MAX_CREDENTIAL_NAME_CHARS, MAX_CREDENTIAL_PASSWORD_UNITS,
    MAX_CREDENTIAL_USERNAME_UNITS, SessionCredential, valid_credential_password,
    valid_credential_username,
};
use sea_query::{Expr, ExprTrait, Order, Query, SelectStatement};
use serde::Serialize;

use crate::{
    db::{
        self, Executor,
        tables::{StoredCredentials, Users},
    },
    http::ApiError,
    secrets::InstanceKey,
    users::new_id,
};

/// Whose credential: a company's, offered on its devices, or one device's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner<'a> {
    Device(&'a str),
    Company(&'a str),
}

impl Owner<'_> {
    fn column(self) -> StoredCredentials {
        match self {
            Self::Device(_) => StoredCredentials::DeviceId,
            Self::Company(_) => StoredCredentials::CompanyId,
        }
    }

    fn id(self) -> String {
        match self {
            Self::Device(id) | Self::Company(id) => id.to_owned(),
        }
    }
}

/// Who last changed a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdatedBy {
    pub user_id: String,
    pub name: String,
}

/// A credential as the website and the API see it: never its password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Credential {
    pub id: String,
    pub name: String,
    pub username: String,
    pub owner: CredentialOwner,
    pub company_id: Option<String>,
    pub device_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// `None` once the user is deleted.
    pub updated_by: Option<UpdatedBy>,
}

impl Credential {
    /// As a session's listing shows it.
    pub fn for_session(self) -> SessionCredential {
        SessionCredential {
            id: self.id,
            name: self.name,
            username: self.username,
            owner: self.owner,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    company_id: Option<String>,
    device_id: Option<String>,
    name: String,
    username: String,
    created_at: i64,
    updated_at: i64,
    updated_by_user_id: Option<String>,
    updated_by_name: Option<String>,
}

impl From<Row> for Credential {
    fn from(row: Row) -> Self {
        Self {
            owner: if row.device_id.is_some() {
                CredentialOwner::Device
            } else {
                CredentialOwner::Company
            },
            updated_by: row.updated_by_user_id.map(|user_id| UpdatedBy {
                user_id,
                name: row.updated_by_name.unwrap_or_default(),
            }),
            id: row.id,
            company_id: row.company_id,
            device_id: row.device_id,
            name: row.name,
            username: row.username,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn select() -> SelectStatement {
    let column = |column| (StoredCredentials::Table, column);
    Query::select()
        .columns([
            column(StoredCredentials::Id),
            column(StoredCredentials::CompanyId),
            column(StoredCredentials::DeviceId),
            column(StoredCredentials::Name),
            column(StoredCredentials::Username),
            column(StoredCredentials::CreatedAt),
            column(StoredCredentials::UpdatedAt),
            column(StoredCredentials::UpdatedByUserId),
        ])
        .expr_as(
            Expr::cust("COALESCE(NULLIF(users.display_name, ''), users.email)"),
            "updated_by_name",
        )
        .from(StoredCredentials::Table)
        .left_join(
            Users::Table,
            Expr::col((Users::Table, Users::Id)).equals(column(StoredCredentials::UpdatedByUserId)),
        )
        .order_by(column(StoredCredentials::NameKey), Order::Asc)
        .order_by(column(StoredCredentials::Id), Order::Asc)
        .to_owned()
}

/// `owner`'s credentials, by name.
pub async fn list(executor: &mut impl Executor, owner: Owner<'_>) -> db::Result<Vec<Credential>> {
    let rows: Vec<Row> = executor
        .fetch_all(
            &select()
                .and_where(Expr::col((StoredCredentials::Table, owner.column())).eq(owner.id()))
                .to_owned(),
        )
        .await?;
    Ok(rows.into_iter().map(Credential::from).collect())
}

/// The credentials a device is offered: its own by name, then its
/// company's by name. A device in no company has only its own.
pub async fn offered(
    executor: &mut impl Executor,
    device_id: &str,
    company_id: Option<&str>,
) -> db::Result<Vec<Credential>> {
    let mut credentials = list(executor, Owner::Device(device_id)).await?;
    if let Some(company_id) = company_id {
        credentials.extend(list(executor, Owner::Company(company_id)).await?);
    }
    Ok(credentials)
}

/// The credential `id`, if there is one.
pub async fn get(executor: &mut impl Executor, id: &str) -> db::Result<Option<Credential>> {
    let row: Option<Row> = executor
        .fetch_optional(
            &select()
                .and_where(Expr::col((StoredCredentials::Table, StoredCredentials::Id)).eq(id))
                .to_owned(),
        )
        .await?;
    Ok(row.map(Credential::from))
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message.into()).with_code("invalid_credential")
}

fn name_taken() -> ApiError {
    ApiError::conflict("a credential here already has that name").with_code("name_taken")
}

/// A credential's name, trimmed: one line of 1 to
/// [`MAX_CREDENTIAL_NAME_CHARS`] characters.
pub fn check_name(name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_CREDENTIAL_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "a credential's name is one line of 1 to {MAX_CREDENTIAL_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

/// A username, trimmed, as a Windows prompt takes it.
pub fn check_username(username: &str) -> Result<String, ApiError> {
    let username = username.trim();
    if !valid_credential_username(username) {
        return Err(invalid(format!(
            "a username is one line of at most {MAX_CREDENTIAL_USERNAME_UNITS} UTF-16 code units, such as .\\Administrator, CONTOSO\\admin or admin@contoso.com"
        )));
    }
    Ok(username.to_owned())
}

/// A password as a Windows prompt takes it, as given: it isn't trimmed.
pub fn check_password(password: &str) -> Result<(), ApiError> {
    if !valid_credential_password(password) {
        return Err(invalid(format!(
            "a password is 1 to {MAX_CREDENTIAL_PASSWORD_UNITS} UTF-16 code units, without a NUL"
        )));
    }
    Ok(())
}

/// The key a name is unique by among its owner's credentials.
fn name_key(name: &str) -> String {
    name.to_lowercase()
}

/// The encryption context of a credential's password, so a sealed value
/// copied to another row no longer opens.
fn password_context(id: &str) -> String {
    format!("credential:{id}")
}

/// Refuses `name` when another of `owner`'s credentials than `except` has it.
async fn check_name_free(
    executor: &mut impl Executor,
    owner: Owner<'_>,
    name: &str,
    except: Option<&str>,
) -> Result<(), ApiError> {
    let mut query = Query::select();
    query
        .column(StoredCredentials::Id)
        .from(StoredCredentials::Table)
        .and_where(Expr::col(owner.column()).eq(owner.id()))
        .and_where(Expr::col(StoredCredentials::NameKey).eq(name_key(name)));
    if let Some(except) = except {
        query.and_where(Expr::col(StoredCredentials::Id).ne(except));
    }
    let taken: Option<(String,)> = executor.fetch_optional(&query).await?;
    match taken {
        Some(_) => Err(name_taken()),
        None => Ok(()),
    }
}

/// A unique index refused a name another request took meanwhile.
fn taken_meanwhile(error: sqlx::Error) -> ApiError {
    match &error {
        sqlx::Error::Database(database) if database.is_unique_violation() => name_taken(),
        _ => error.into(),
    }
}

/// A new credential's fields, already checked with [`check_name`],
/// [`check_username`] and [`check_password`].
pub struct NewCredential<'a> {
    pub name: &'a str,
    pub username: &'a str,
    pub password: &'a str,
}

/// Adds a credential to `owner`, which the caller has found and may manage.
pub async fn create(
    executor: &mut impl Executor,
    key: &InstanceKey,
    owner: Owner<'_>,
    new: NewCredential<'_>,
    user_id: &str,
    now: i64,
) -> Result<Credential, ApiError> {
    check_name_free(executor, owner, new.name, None).await?;
    let id = new_id();
    let sealed = key.encrypt(&password_context(&id), new.password.as_bytes());
    let (company_id, device_id) = match owner {
        Owner::Company(id) => (Some(id), None),
        Owner::Device(id) => (None, Some(id)),
    };
    executor
        .execute(
            &Query::insert()
                .into_table(StoredCredentials::Table)
                .columns([
                    StoredCredentials::Id,
                    StoredCredentials::CompanyId,
                    StoredCredentials::DeviceId,
                    StoredCredentials::Name,
                    StoredCredentials::NameKey,
                    StoredCredentials::Username,
                    StoredCredentials::PasswordEncrypted,
                    StoredCredentials::CreatedAt,
                    StoredCredentials::UpdatedAt,
                    StoredCredentials::UpdatedByUserId,
                ])
                .values_panic([
                    id.as_str().into(),
                    company_id.into(),
                    device_id.into(),
                    new.name.into(),
                    name_key(new.name).into(),
                    new.username.into(),
                    sealed.into(),
                    now.into(),
                    now.into(),
                    user_id.into(),
                ])
                .to_owned(),
        )
        .await
        .map_err(taken_meanwhile)?;
    get(executor, &id).await?.ok_or_else(ApiError::internal)
}

/// A change to a credential, already checked. `password` `None` keeps it.
pub struct CredentialChange<'a> {
    pub name: &'a str,
    pub username: &'a str,
    pub password: Option<&'a str>,
}

/// Changes `credential`, which the caller has found and may manage.
pub async fn update(
    executor: &mut impl Executor,
    key: &InstanceKey,
    credential: &Credential,
    change: CredentialChange<'_>,
    user_id: &str,
    now: i64,
) -> Result<Credential, ApiError> {
    let owner = owner_of(credential);
    check_name_free(executor, owner, change.name, Some(&credential.id)).await?;
    let mut update = Query::update();
    update
        .table(StoredCredentials::Table)
        .value(StoredCredentials::Name, change.name)
        .value(StoredCredentials::NameKey, name_key(change.name))
        .value(StoredCredentials::Username, change.username)
        .value(StoredCredentials::UpdatedAt, now)
        .value(StoredCredentials::UpdatedByUserId, user_id)
        .and_where(Expr::col(StoredCredentials::Id).eq(credential.id.as_str()));
    if let Some(password) = change.password {
        update.value(
            StoredCredentials::PasswordEncrypted,
            key.encrypt(&password_context(&credential.id), password.as_bytes()),
        );
    }
    executor.execute(&update).await.map_err(taken_meanwhile)?;
    get(executor, &credential.id)
        .await?
        .ok_or_else(ApiError::internal)
}

/// Deletes the credential `id`.
pub async fn delete(executor: &mut impl Executor, id: &str) -> db::Result<u64> {
    executor
        .execute(
            &Query::delete()
                .from_table(StoredCredentials::Table)
                .and_where(Expr::col(StoredCredentials::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// Whose `credential` is.
pub fn owner_of(credential: &Credential) -> Owner<'_> {
    match (&credential.device_id, &credential.company_id) {
        (Some(device_id), _) => Owner::Device(device_id),
        (None, company_id) => Owner::Company(company_id.as_deref().unwrap_or_default()),
    }
}

/// The password of the credential `id`, opened to send it to an Agent for
/// a fill. Nothing else may call this.
pub async fn open_password(
    executor: &mut impl Executor,
    key: &InstanceKey,
    id: &str,
) -> Result<String, ApiError> {
    let row: Option<(Vec<u8>,)> = executor
        .fetch_optional(
            &Query::select()
                .column(StoredCredentials::PasswordEncrypted)
                .from(StoredCredentials::Table)
                .and_where(Expr::col(StoredCredentials::Id).eq(id))
                .to_owned(),
        )
        .await?;
    let (sealed,) = row.ok_or_else(|| {
        ApiError::not_found("no such credential").with_code("credential_not_found")
    })?;
    key.decrypt(&password_context(id), &sealed)
        .and_then(|plain| Ok(String::from_utf8(plain)?))
        .map_err(|error| {
            // The error says why it didn't open, never what it holds.
            tracing::error!(credential_id = id, error = %error, "could not open a stored credential's password");
            ApiError::internal()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_one_trimmed_line() {
        assert_eq!(check_name("  Local admin ").unwrap(), "Local admin");
        assert!(check_name("   ").is_err());
        assert!(check_name("a\nb").is_err());
        assert!(check_name(&"é".repeat(80)).is_ok());
        assert!(check_name(&"é".repeat(81)).is_err());
        assert_eq!(name_key("Local ADMIN"), name_key("local admin"));
    }

    #[test]
    fn usernames_are_trimmed_and_passwords_kept_as_given() {
        assert_eq!(
            check_username(" .\\Administrator ").unwrap(),
            ".\\Administrator"
        );
        assert!(check_username("a\tb").is_err());
        assert!(check_password(" spaced ").is_ok());
        assert!(check_password("").is_err());
        assert!(check_password("a\0b").is_err());
    }
}
