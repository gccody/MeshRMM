//! Script parameters on the server: reading a script's declaration, checking
//! the values a run, job, policy or alert rule gives against it, keeping a
//! job's values encrypted until its devices run it, and naming the device a
//! run is on. The rules themselves are in
//! [`meshrmm_protocol_types::script_parameters`]; see
//! docs/toolbox.md#parameters.

use meshrmm_protocol_types::{
    ParameterKind, ParameterValues, ScriptDevice, ScriptParameter, ScriptParameterValue,
    resolve_parameters,
};
use sea_query::{Expr, ExprTrait, Query};

use crate::{
    db::{
        self, Executor,
        tables::{Agents, Companies},
    },
    http::ApiError,
    secrets::InstanceKey,
};

/// A script's stored declaration. A declaration that doesn't parse, which
/// only a damaged database has, reads as no parameters and is logged.
pub fn declared(script_id: &str, stored: &str) -> Vec<ScriptParameter> {
    serde_json::from_str(stored).unwrap_or_else(|error| {
        tracing::error!(script_id, %error, "stored script parameters don't parse");
        Vec::new()
    })
}

/// A declaration as stored.
pub fn store(parameters: &[ScriptParameter]) -> String {
    serde_json::to_string(parameters).expect("parameters serialize")
}

/// `values` checked against `parameters` with their defaults, or a 400
/// `invalid_parameters` that says what's wrong.
pub fn resolve(
    parameters: &[ScriptParameter],
    values: &ParameterValues,
) -> Result<Vec<ScriptParameterValue>, ApiError> {
    resolve_parameters(parameters, values).map_err(invalid)
}

pub fn invalid(message: String) -> ApiError {
    ApiError::bad_request(message).with_code("invalid_parameters")
}

/// Checks values that a policy or an alert rule keeps: they resolve against
/// the script, and give no secret, which a saved setting keeps in a secret
/// custom field instead. Returns them without empty values.
pub fn check_saved(
    parameters: &[ScriptParameter],
    values: ParameterValues,
) -> Result<ParameterValues, ApiError> {
    let values: ParameterValues = values
        .into_iter()
        .map(|(name, value)| (name, value.trim().to_owned()))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    if let Some(secret) = parameters.iter().find(|parameter| {
        parameter.kind == ParameterKind::Secret && values.contains_key(&parameter.name)
    }) {
        return Err(ApiError::bad_request(format!(
            "saved automation doesn't keep secrets: leave \u{201c}{}\u{201d} empty, and have the script read a secret custom field instead",
            secret.display_name()
        ))
        .with_code("invalid_parameters"));
    }
    resolve(parameters, &values)?;
    Ok(values)
}

/// Values a policy or alert rule keeps, as stored: a JSON object, or `None`
/// for none.
pub fn store_values(values: &ParameterValues) -> Option<String> {
    (!values.is_empty()).then(|| serde_json::to_string(values).expect("values serialize"))
}

/// Values a policy or alert rule keeps. Ones that don't parse, which only a
/// damaged database has, read as none and are logged.
pub fn stored_values(stored: Option<&str>) -> ParameterValues {
    stored
        .map(|text| {
            serde_json::from_str(text).unwrap_or_else(|error| {
                tracing::error!(%error, "stored parameter values don't parse");
                ParameterValues::new()
            })
        })
        .unwrap_or_default()
}

/// What encrypting a job's values binds them to, so they decrypt only as
/// that job's.
fn job_context(job_id: &str) -> String {
    format!("job-parameters:{job_id}")
}

/// A job's resolved values, encrypted for its row; `None` without any.
pub fn seal_job_values(
    key: &InstanceKey,
    job_id: &str,
    values: &[ScriptParameterValue],
) -> Option<Vec<u8>> {
    (!values.is_empty()).then(|| {
        key.encrypt(
            &job_context(job_id),
            &serde_json::to_vec(values).expect("values serialize"),
        )
    })
}

/// A job's values from its row.
pub fn open_job_values(
    key: &InstanceKey,
    job_id: &str,
    sealed: Option<&[u8]>,
) -> anyhow::Result<Vec<ScriptParameterValue>> {
    let Some(sealed) = sealed else {
        return Ok(Vec::new());
    };
    let plaintext = key.decrypt(&job_context(job_id), sealed)?;
    Ok(serde_json::from_slice(&plaintext)?)
}

/// The device a run is on, for the script's `MESHRMM_DEVICE_*` and
/// `MESHRMM_COMPANY_NAME` variables; `None` for a device that's gone.
pub async fn script_device(
    executor: &mut impl Executor,
    device_id: &str,
) -> db::Result<Option<ScriptDevice>> {
    let row: Option<(String, Option<String>)> = executor
        .fetch_optional(
            &Query::select()
                .column((Agents::Table, Agents::Name))
                .column((Companies::Table, Companies::Name))
                .from(Agents::Table)
                .left_join(
                    Companies::Table,
                    Expr::col((Companies::Table, Companies::Id))
                        .equals((Agents::Table, Agents::CompanyId)),
                )
                .and_where(Expr::col((Agents::Table, Agents::Id)).eq(device_id))
                .to_owned(),
        )
        .await?;
    Ok(row.map(|(name, company)| ScriptDevice {
        id: device_id.to_owned(),
        name,
        company: company.unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameter(name: &str, kind: ParameterKind) -> ScriptParameter {
        ScriptParameter {
            name: name.into(),
            label: String::new(),
            kind,
            options: Vec::new(),
            default: None,
            required: false,
            description: String::new(),
        }
    }

    #[test]
    fn saved_values_never_hold_secrets() {
        let parameters = [
            parameter("folder", ParameterKind::Text),
            parameter("password", ParameterKind::Secret),
        ];
        let values: ParameterValues = [
            ("folder".to_owned(), " C:\\Temp ".to_owned()),
            ("password".to_owned(), "  ".to_owned()),
        ]
        .into();
        let kept = check_saved(&parameters, values).unwrap();
        assert_eq!(
            kept,
            ParameterValues::from([("folder".to_owned(), "C:\\Temp".to_owned())]),
            "trimmed, and the empty secret dropped"
        );
        let secret = ParameterValues::from([("password".to_owned(), "hunter2".to_owned())]);
        let error = check_saved(&parameters, secret).unwrap_err();
        assert!(error.message().contains("secret custom field"), "{error:?}");
        assert_eq!(store_values(&ParameterValues::new()), None);
        assert_eq!(stored_values(store_values(&kept).as_deref()), kept);
        assert!(stored_values(Some("not json")).is_empty());
    }

    #[test]
    fn job_values_only_open_as_their_job() {
        let dir = tempfile::tempdir().unwrap();
        let key = InstanceKey::load_or_create(dir.path()).unwrap();
        let values = vec![ScriptParameterValue {
            name: "password".into(),
            value: "hunter2".into(),
            secret: true,
        }];
        let sealed = seal_job_values(&key, "job-1", &values).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("hunter2"));
        assert_eq!(
            open_job_values(&key, "job-1", Some(&sealed)).unwrap(),
            values
        );
        assert!(open_job_values(&key, "job-2", Some(&sealed)).is_err());
        assert_eq!(seal_job_values(&key, "job-1", &[]), None);
        assert!(open_job_values(&key, "job-1", None).unwrap().is_empty());
    }
}
