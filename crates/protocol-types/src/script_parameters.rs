//! Script parameters: the values a toolbox script asks for each time it
//! runs, which it reads as `MESHRMM_PARAM_<NAME>` environment variables.
//! See docs/toolbox.md#parameters.
//!
//! A script declares its parameters; whoever runs it (a person, a job, a
//! policy, an alert rule) gives values for them by name. The server checks
//! the values against the declaration with [`resolve_parameters`], fills in
//! defaults, and sends the Agent only the result.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{MAX_FIELD_KEY_CHARS, valid_field_key};

/// The most parameters a script declares.
pub const MAX_SCRIPT_PARAMETERS: usize = 20;
/// A parameter's label, in characters.
pub const MAX_PARAMETER_LABEL_CHARS: usize = 80;
pub const MAX_PARAMETER_DESCRIPTION_BYTES: usize = 500;
/// The most options a choice offers, and each option's length in characters.
pub const MAX_PARAMETER_OPTIONS: usize = 50;
pub const MAX_PARAMETER_OPTION_CHARS: usize = 120;
/// A value, in bytes. Every value goes in one environment variable, and
/// Windows keeps a process's whole environment under 32,767 characters.
pub const MAX_PARAMETER_VALUE_BYTES: usize = 1024;
/// The prefix of the environment variable that carries a parameter's value.
pub const PARAMETER_VARIABLE_PREFIX: &str = "MESHRMM_PARAM_";
/// A secret this short is not hidden in the run's output, where replacing
/// it would hide ordinary text too.
pub const MIN_MASKED_SECRET_CHARS: usize = 4;
/// What a secret's value is replaced with in output and records.
pub const SECRET_MASK: &str = "********";

/// What a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterKind {
    /// Any text on one line.
    Text,
    /// A decimal number, such as `30` or `-2.5`.
    Number,
    /// `true` or `false`.
    Boolean,
    /// One of the parameter's options.
    Choice,
    /// Text that is never shown again once given, and is hidden in the run's
    /// output. It has no default.
    Secret,
}

impl ParameterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Choice => "choice",
            Self::Secret => "secret",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Number => "Number",
            Self::Boolean => "Yes or no",
            Self::Choice => "Choice",
            Self::Secret => "Secret",
        }
    }
}

/// A parameter a script declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptParameter {
    /// A lowercase letter, then lowercase letters, digits and underscores,
    /// as a custom field's key: `target_folder` is read as
    /// `MESHRMM_PARAM_TARGET_FOLDER`.
    pub name: String,
    /// What the run dialog calls it; the name when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    pub kind: ParameterKind,
    /// A choice's options, in the order offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// The value when a run gives none. Secrets have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// A run must have a value, its own or the default.
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

impl ScriptParameter {
    /// What people see it called: its label, or else its name.
    pub fn display_name(&self) -> &str {
        if self.label.is_empty() {
            &self.name
        } else {
            &self.label
        }
    }
}

/// The values a run gives, by parameter name. An empty value is no value.
pub type ParameterValues = BTreeMap<String, String>;

/// A parameter's value as the Agent gets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptParameterValue {
    pub name: String,
    pub value: String,
    /// Hidden in the run's output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
}

/// The environment variable a script reads the parameter `name` from, such
/// as `MESHRMM_PARAM_TARGET_FOLDER`.
pub fn parameter_variable(name: &str) -> String {
    format!("{PARAMETER_VARIABLE_PREFIX}{}", name.to_ascii_uppercase())
}

fn one_line(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// Checks a script's parameters, trimming labels, options and defaults and
/// dropping empty defaults. The message says what's wrong.
pub fn validate_parameters(parameters: &mut [ScriptParameter]) -> Result<(), String> {
    if parameters.len() > MAX_SCRIPT_PARAMETERS {
        return Err(format!(
            "a script has at most {MAX_SCRIPT_PARAMETERS} parameters"
        ));
    }
    for parameter in parameters.iter_mut() {
        let name = parameter.name.trim().to_owned();
        parameter.name.clone_from(&name);
        if !valid_field_key(&name) {
            return Err(format!(
                "parameter names start with a lowercase letter, then up to {} lowercase letters, digits and underscores: \u{201c}{name}\u{201d} doesn't",
                MAX_FIELD_KEY_CHARS - 1
            ));
        }
        let label = parameter.label.trim().to_owned();
        parameter.label = label;
        if parameter.label.chars().count() > MAX_PARAMETER_LABEL_CHARS
            || !one_line(&parameter.label)
        {
            return Err(format!(
                "the label of \u{201c}{name}\u{201d} is one line of at most {MAX_PARAMETER_LABEL_CHARS} characters"
            ));
        }
        if parameter.description.len() > MAX_PARAMETER_DESCRIPTION_BYTES
            || parameter
                .description
                .chars()
                .any(|c| c.is_control() && c != '\n')
        {
            return Err(format!(
                "the description of \u{201c}{name}\u{201d} is at most {MAX_PARAMETER_DESCRIPTION_BYTES} bytes"
            ));
        }
        if parameter.kind == ParameterKind::Choice {
            for option in &mut parameter.options {
                *option = option.trim().to_owned();
            }
            let options = &parameter.options;
            if options.is_empty() || options.len() > MAX_PARAMETER_OPTIONS {
                return Err(format!(
                    "the choice \u{201c}{name}\u{201d} has from 1 to {MAX_PARAMETER_OPTIONS} options"
                ));
            }
            for (position, option) in options.iter().enumerate() {
                if option.is_empty()
                    || option.chars().count() > MAX_PARAMETER_OPTION_CHARS
                    || !one_line(option)
                {
                    return Err(format!(
                        "each option of \u{201c}{name}\u{201d} is one line of 1 to {MAX_PARAMETER_OPTION_CHARS} characters"
                    ));
                }
                if options[..position].contains(option) {
                    return Err(format!(
                        "\u{201c}{name}\u{201d} offers \u{201c}{option}\u{201d} twice"
                    ));
                }
            }
        } else {
            parameter.options.clear();
        }
        if let Some(default) = &mut parameter.default {
            let trimmed = default.trim();
            if trimmed.is_empty() {
                parameter.default = None;
            } else {
                *default = trimmed.to_owned();
            }
        }
        if let Some(default) = &parameter.default {
            if parameter.kind == ParameterKind::Secret {
                return Err(format!(
                    "the secret \u{201c}{name}\u{201d} can't have a default: give it when the script runs, or keep it in a secret custom field"
                ));
            }
            check_value(parameter, default)
                .map_err(|problem| format!("the default of {problem}"))?;
        }
    }
    for (index, parameter) in parameters.iter().enumerate() {
        if parameters[..index]
            .iter()
            .any(|other| other.name == parameter.name)
        {
            return Err(format!(
                "two parameters are named \u{201c}{}\u{201d}",
                parameter.name
            ));
        }
    }
    Ok(())
}

/// Checks `value` (already trimmed, not empty) against what `parameter`
/// takes. The message begins with the parameter's name.
fn check_value(parameter: &ScriptParameter, value: &str) -> Result<(), String> {
    let name = parameter.display_name();
    if value.len() > MAX_PARAMETER_VALUE_BYTES {
        return Err(format!(
            "\u{201c}{name}\u{201d} is at most {MAX_PARAMETER_VALUE_BYTES} bytes"
        ));
    }
    if !one_line(value) {
        return Err(format!("\u{201c}{name}\u{201d} is one line of text"));
    }
    match parameter.kind {
        ParameterKind::Text | ParameterKind::Secret => Ok(()),
        ParameterKind::Number => value
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite() && !value.contains(['e', 'E', 'x', 'X']))
            .map(|_| ())
            .ok_or_else(|| format!("\u{201c}{name}\u{201d} is a number, such as 30 or 2.5")),
        ParameterKind::Boolean => matches!(value, "true" | "false")
            .then_some(())
            .ok_or_else(|| format!("\u{201c}{name}\u{201d} is true or false")),
        ParameterKind::Choice => parameter
            .options
            .iter()
            .any(|option| option == value)
            .then_some(())
            .ok_or_else(|| {
                format!(
                    "\u{201c}{name}\u{201d} is one of {}",
                    parameter
                        .options
                        .iter()
                        .map(|option| format!("\u{201c}{option}\u{201d}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
    }
}

/// The values a run of a script with `parameters` gets from `values`: each
/// given value, else the default, checked against its parameter, in the
/// order the script declares them. A parameter with neither is left out,
/// unless it is required. Fails on a value for a parameter the script
/// doesn't have, a value its parameter doesn't take, or a required
/// parameter with no value.
pub fn resolve_parameters(
    parameters: &[ScriptParameter],
    values: &ParameterValues,
) -> Result<Vec<ScriptParameterValue>, String> {
    if let Some(unknown) = values
        .keys()
        .find(|name| !parameters.iter().any(|parameter| &parameter.name == *name))
    {
        return Err(format!(
            "the script has no parameter \u{201c}{unknown}\u{201d}"
        ));
    }
    let mut resolved = Vec::new();
    let mut missing = Vec::new();
    for parameter in parameters {
        let given = values
            .get(&parameter.name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let Some(value) = given.or(parameter.default.as_deref()) else {
            if parameter.required {
                missing.push(format!("\u{201c}{}\u{201d}", parameter.display_name()));
            }
            continue;
        };
        check_value(parameter, value)?;
        resolved.push(ScriptParameterValue {
            name: parameter.name.clone(),
            value: value.to_owned(),
            secret: parameter.kind == ParameterKind::Secret,
        });
    }
    if !missing.is_empty() {
        return Err(format!(
            "the script needs a value for {}",
            missing.join(", ")
        ));
    }
    Ok(resolved)
}

/// Whether a run with no values of its own has what it needs: every
/// required parameter has a default.
pub fn runs_with_defaults(parameters: &[ScriptParameter]) -> bool {
    parameters
        .iter()
        .all(|parameter| !parameter.required || parameter.default.is_some())
}

/// `values` with each secret's value replaced by [`SECRET_MASK`], for an
/// audit record.
pub fn masked_values(values: &[ScriptParameterValue]) -> BTreeMap<&str, &str> {
    values
        .iter()
        .map(|value| {
            let shown = if value.secret {
                SECRET_MASK
            } else {
                value.value.as_str()
            };
            (value.name.as_str(), shown)
        })
        .collect()
}

/// `text` with every secret's value of at least [`MIN_MASKED_SECRET_CHARS`]
/// characters replaced by [`SECRET_MASK`], longest first so one that
/// contains another is hidden whole.
pub fn mask_secrets(text: &str, values: &[ScriptParameterValue]) -> String {
    let mut secrets: Vec<&str> = values
        .iter()
        .filter(|value| value.secret && value.value.chars().count() >= MIN_MASKED_SECRET_CHARS)
        .map(|value| value.value.as_str())
        .collect();
    if secrets.is_empty() {
        return text.to_owned();
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut masked = text.to_owned();
    for secret in secrets {
        if masked.contains(secret) {
            masked = masked.replace(secret, SECRET_MASK);
        }
    }
    masked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameter(name: &str, kind: ParameterKind) -> ScriptParameter {
        ScriptParameter {
            name: name.to_owned(),
            label: String::new(),
            kind,
            options: Vec::new(),
            default: None,
            required: false,
            description: String::new(),
        }
    }

    fn values(pairs: &[(&str, &str)]) -> ParameterValues {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn declarations_are_checked_and_tidied() {
        let mut choice = parameter("mode", ParameterKind::Choice);
        choice.options = vec![" quick ".into(), "full".into()];
        choice.default = Some(" quick ".into());
        choice.label = "  Scan mode ".into();
        let mut text = parameter(" folder ", ParameterKind::Text);
        text.default = Some("   ".into());
        let mut parameters = vec![choice, text];
        validate_parameters(&mut parameters).unwrap();
        assert_eq!(parameters[0].options, ["quick", "full"]);
        assert_eq!(parameters[0].default.as_deref(), Some("quick"));
        assert_eq!(parameters[0].label, "Scan mode");
        assert_eq!(parameters[1].name, "folder");
        assert_eq!(parameters[1].default, None, "an empty default is none");

        let invalid = [
            {
                let mut p = parameter("Folder", ParameterKind::Text);
                p.label = "x".into();
                p
            },
            parameter("1st", ParameterKind::Text),
            parameter("choice", ParameterKind::Choice),
            {
                let mut p = parameter("pick", ParameterKind::Choice);
                p.options = vec!["a".into(), "a".into()];
                p
            },
            {
                let mut p = parameter("pick", ParameterKind::Choice);
                p.options = vec!["a".into()];
                p.default = Some("b".into());
                p
            },
            {
                let mut p = parameter("password", ParameterKind::Secret);
                p.default = Some("hunter2".into());
                p
            },
            {
                let mut p = parameter("days", ParameterKind::Number);
                p.default = Some("ten".into());
                p
            },
            {
                let mut p = parameter("flag", ParameterKind::Boolean);
                p.default = Some("yes".into());
                p
            },
            {
                let mut p = parameter("label", ParameterKind::Text);
                p.label = "two\nlines".into();
                p
            },
        ];
        for invalid in invalid {
            let name = invalid.name.clone();
            assert!(
                validate_parameters(&mut [invalid]).is_err(),
                "{name} should be refused"
            );
        }
        let mut twice = [
            parameter("same", ParameterKind::Text),
            parameter("same", ParameterKind::Number),
        ];
        assert!(validate_parameters(&mut twice).is_err());
        let mut many: Vec<_> = (0..=MAX_SCRIPT_PARAMETERS)
            .map(|index| parameter(&format!("p{index}"), ParameterKind::Text))
            .collect();
        assert!(validate_parameters(&mut many).is_err());
        many.pop();
        assert!(validate_parameters(&mut many).is_ok());
    }

    #[test]
    fn options_are_dropped_from_other_kinds() {
        let mut text = parameter("note", ParameterKind::Text);
        text.options = vec!["left over".into()];
        let mut parameters = [text];
        validate_parameters(&mut parameters).unwrap();
        assert!(parameters[0].options.is_empty());
    }

    #[test]
    fn runs_get_given_values_then_defaults() {
        let mut days = parameter("days", ParameterKind::Number);
        days.default = Some("30".into());
        days.required = true;
        let mut mode = parameter("mode", ParameterKind::Choice);
        mode.options = vec!["quick".into(), "full".into()];
        let password = parameter("password", ParameterKind::Secret);
        let mut verbose = parameter("verbose", ParameterKind::Boolean);
        verbose.label = "Verbose".into();
        let parameters = [days, mode, password, verbose];

        let resolved = resolve_parameters(
            &parameters,
            &values(&[("mode", " full "), ("password", "s3cret!"), ("verbose", "")]),
        )
        .unwrap();
        assert_eq!(
            resolved,
            [
                ScriptParameterValue {
                    name: "days".into(),
                    value: "30".into(),
                    secret: false
                },
                ScriptParameterValue {
                    name: "mode".into(),
                    value: "full".into(),
                    secret: false
                },
                ScriptParameterValue {
                    name: "password".into(),
                    value: "s3cret!".into(),
                    secret: true
                },
            ],
            "defaults fill in, values are trimmed, and empty ones are left out"
        );
        assert_eq!(masked_values(&resolved).get("password"), Some(&SECRET_MASK));

        for (given, problem) in [
            (values(&[("days", "-2.5")]), None),
            (values(&[("days", "1e9")]), Some("number")),
            (values(&[("days", "NaN")]), Some("number")),
            (values(&[("mode", "partial")]), Some("one of")),
            (values(&[("verbose", "yes")]), Some("true or false")),
            (values(&[("other", "x")]), Some("no parameter")),
            (values(&[("password", "a\nb")]), Some("one line")),
            (
                values(&[("password", &"x".repeat(MAX_PARAMETER_VALUE_BYTES + 1))]),
                Some("at most"),
            ),
        ] {
            let result = resolve_parameters(&parameters, &given);
            match problem {
                None => assert!(result.is_ok(), "{given:?}: {result:?}"),
                Some(problem) => {
                    let error = result.unwrap_err();
                    assert!(error.contains(problem), "{given:?}: {error}");
                }
            }
        }
    }

    #[test]
    fn required_parameters_without_values_are_named() {
        let mut folder = parameter("folder", ParameterKind::Text);
        folder.required = true;
        folder.label = "Folder".into();
        let mut key = parameter("key", ParameterKind::Secret);
        key.required = true;
        let parameters = [folder, key];
        let error = resolve_parameters(&parameters, &ParameterValues::new()).unwrap_err();
        assert_eq!(
            error,
            "the script needs a value for \u{201c}Folder\u{201d}, \u{201c}key\u{201d}"
        );
        assert!(!runs_with_defaults(&parameters));
        assert!(runs_with_defaults(&[parameter("x", ParameterKind::Text)]));
    }

    #[test]
    fn secrets_are_hidden_in_output() {
        let values = [
            ScriptParameterValue {
                name: "short".into(),
                value: "abc".into(),
                secret: true,
            },
            ScriptParameterValue {
                name: "key".into(),
                value: "hunter2".into(),
                secret: true,
            },
            ScriptParameterValue {
                name: "longer".into(),
                value: "hunter2-and-more".into(),
                secret: true,
            },
            ScriptParameterValue {
                name: "user".into(),
                value: "alice".into(),
                secret: false,
            },
        ];
        assert_eq!(
            mask_secrets("key hunter2, hunter2-and-more, abc, alice", &values),
            "key ********, ********, abc, alice"
        );
        assert_eq!(mask_secrets("nothing", &values[3..]), "nothing");
    }

    #[test]
    fn values_serialize_without_defaults() {
        let value = ScriptParameterValue {
            name: "a".into(),
            value: "b".into(),
            secret: false,
        };
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"name":"a","value":"b"}"#
        );
        let parameter: ScriptParameter =
            serde_json::from_str(r#"{"name":"a","kind":"boolean"}"#).unwrap();
        assert!(!parameter.required && parameter.default.is_none());
        assert_eq!(
            parameter_variable("target_folder"),
            "MESHRMM_PARAM_TARGET_FOLDER"
        );
    }
}
