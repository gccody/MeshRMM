//! Which updates an install holds back: those a rule blocks, and those a
//! policy waits to install until they have been out for a while. The server
//! matches the same rules against what devices report as the Agent does
//! against what it finds when it installs. See docs/patch-management.md.
use serde::{Deserialize, Serialize};

use crate::{MAX_UPDATE_ID_CHARS, PendingUpdate, UpdateCategory, UpdateManager};

/// The most rules an instance keeps, all of which an install may carry.
pub const MAX_UPDATE_RULES: usize = 500;
/// The longest a policy waits after an update comes out.
pub const MAX_APPROVAL_DAYS: u32 = 365;
/// The most times a user may postpone a restart, and for how long each time.
pub const MAX_RESTART_POSTPONES: u32 = 20;
pub const MIN_RESTART_POSTPONE_MINUTES: u32 = 5;
pub const MAX_RESTART_POSTPONE_MINUTES: u32 = 24 * 60;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// The updates a rule is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "match", rename_all = "snake_case")]
pub enum UpdateMatch {
    /// A Windows update by its Knowledge Base article, `KB5034441`.
    Kb { kb: String },
    /// A Linux package by its name without an architecture, and its version
    /// or every version. `*` stands for any text in either.
    Package {
        package: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    /// Any update by its title, in which `*` stands for any text and case
    /// doesn't matter, or by its exact ID.
    Update { update: String },
}

/// Whether `text` is `pattern`, where `*` stands for any text.
fn wildcard(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.collect::<Vec<_>>();
    let Some(last) = parts.pop() else {
        // No `*`: the whole text.
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// An RPM package's name without the architecture that ends its ID.
pub fn without_architecture(id: &str) -> &str {
    match id.rsplit_once('.') {
        Some((
            name,
            "noarch" | "x86_64" | "i386" | "i486" | "i586" | "i686" | "aarch64" | "armv6hl"
            | "armv7hl" | "ppc64le" | "s390x" | "riscv64",
        )) => name,
        _ => id,
    }
}

impl UpdateMatch {
    /// The rule with its text trimmed and a KB number written `KB5034441`,
    /// or what is wrong with it, in words that follow "the rule".
    ///
    /// Package names and versions reach package managers' command lines and
    /// configuration, so they hold only what names and versions may.
    pub fn validated(self) -> Result<Self, &'static str> {
        match self {
            Self::Kb { kb } => {
                let kb = kb.trim().to_ascii_uppercase();
                let digits = kb.strip_prefix("KB").unwrap_or(&kb).trim();
                if !(4..=9).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("needs a KB number such as KB5034441");
                }
                Ok(Self::Kb {
                    kb: format!("KB{digits}"),
                })
            }
            Self::Package { package, version } => {
                let named = |text: &str, extra: &str| {
                    text.chars().count() <= MAX_UPDATE_ID_CHARS
                        && text.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '*')
                        && text.contains(|c: char| c.is_ascii_alphanumeric())
                        && text
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
                };
                let package = package.trim().to_owned();
                if !named(&package, "*._+-@") {
                    return Err(
                        "needs a package name of letters, digits, . _ + - and @, without its architecture; * stands for any text",
                    );
                }
                let version = version
                    .map(|version| version.trim().to_owned())
                    .filter(|version| !version.is_empty());
                if version
                    .as_deref()
                    .is_some_and(|version| !named(version, "*._+-~^:"))
                {
                    return Err(
                        "needs a version as the package manager writes it, such as 3.0.13-0ubuntu3.4, or none for every version; * stands for any text",
                    );
                }
                Ok(Self::Package { package, version })
            }
            Self::Update { update } => {
                let update = crate::clean_text(&update);
                if update.chars().count() > MAX_UPDATE_ID_CHARS
                    || !update.contains(char::is_alphanumeric)
                {
                    return Err(
                        "needs an update's title or ID, at most 200 characters; * stands for any text",
                    );
                }
                Ok(Self::Update { update })
            }
        }
    }

    /// Whether the rule is about `update`, which `manager` found.
    pub fn matches(&self, manager: UpdateManager, update: &PendingUpdate) -> bool {
        match self {
            Self::Kb { kb } => update.kb.as_deref().is_some_and(|articles| {
                articles
                    .split(',')
                    .any(|article| article.trim().eq_ignore_ascii_case(kb))
            }),
            Self::Package { .. } => match manager {
                UpdateManager::WindowsUpdate | UpdateManager::Softwareupdate => false,
                // An architecture other than the computer's own.
                UpdateManager::Apt => {
                    let name = update.id.split(':').next().unwrap_or_default();
                    self.matches_package(name, update.version.as_deref())
                }
                UpdateManager::Pacman => {
                    self.matches_package(&update.id, update.version.as_deref())
                }
                UpdateManager::Dnf | UpdateManager::Yum | UpdateManager::Zypper => {
                    self.matches_package(
                        without_architecture(&update.id),
                        update.version.as_deref(),
                    ) || update.packages.iter().any(|package| {
                        self.matches_package(
                            without_architecture(&package.name),
                            Some(&package.version),
                        )
                    })
                }
            },
            Self::Update { update: wanted } => {
                *wanted == update.id
                    || wildcard(&wanted.to_lowercase(), &update.title.to_lowercase())
            }
        }
    }

    /// Whether the rule is about the package `name`, without its
    /// architecture, at `version`; one for some versions isn't about a
    /// package whose version isn't known.
    pub fn matches_package(&self, name: &str, version: Option<&str>) -> bool {
        let Self::Package {
            package,
            version: wanted,
        } = self
        else {
            return false;
        };
        wildcard(package, name)
            && wanted
                .as_deref()
                .is_none_or(|wanted| version.is_some_and(|version| wildcard(wanted, version)))
    }

    /// What the rule is about, in words: "KB5034441", "openssl 3.0.13".
    pub fn label(&self) -> String {
        match self {
            Self::Kb { kb } => kb.clone(),
            Self::Package {
                package,
                version: Some(version),
            } => format!("{package} {version}"),
            Self::Package {
                package,
                version: None,
            } => package.clone(),
            Self::Update { update } => update.clone(),
        }
    }
}

/// Updates that are never installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateBlock {
    #[serde(flatten)]
    pub matching: UpdateMatch,
    /// Why, in the words of whoever blocked it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// An update at one version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UpdateVersion {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// How long an update must have been out before an install takes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateApproval {
    /// For security and critical updates; 0 for no wait.
    pub security_days: u32,
    /// For every other update but antivirus definitions, which never wait.
    pub days: u32,
    /// Now, by the server's clock.
    pub now_unix_ms: i64,
    /// The device's pending updates the server knows have been out for long
    /// enough. The Agent goes by the release date of one it doesn't list,
    /// and holds back one with no release date, which is new.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ready: Vec<UpdateVersion>,
    /// Updates approved early.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved: Vec<UpdateMatch>,
}

impl UpdateApproval {
    /// How many days an update in `category` waits.
    pub fn days_for(&self, category: UpdateCategory) -> u32 {
        match category {
            UpdateCategory::Security | UpdateCategory::Critical => self.security_days,
            // Superseded several times a day, so one that waited would never
            // install.
            UpdateCategory::Definition => 0,
            _ => self.days,
        }
    }

    /// Whether an update in `category` that came out at `available_unix_ms`
    /// has been out for long enough.
    pub fn is_ready(&self, category: UpdateCategory, available_unix_ms: i64) -> bool {
        available_unix_ms <= self.now_unix_ms - i64::from(self.days_for(category)) * DAY_MS
    }
}

/// What an install leaves alone among the updates it covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateHolds {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<UpdateBlock>,
    /// Install the updates it covers even when they are blocked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_blocked: bool,
    /// Without it, updates don't wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<UpdateApproval>,
}

impl UpdateHolds {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// The first rule that blocks `update`, whether or not the install
    /// includes blocked updates.
    pub fn block(&self, manager: UpdateManager, update: &PendingUpdate) -> Option<&UpdateBlock> {
        self.blocks
            .iter()
            .find(|block| block.matching.matches(manager, update))
    }

    /// Why an install that covers `update` leaves it alone, or `None` when
    /// it installs it.
    pub fn reason(&self, manager: UpdateManager, update: &PendingUpdate) -> Option<String> {
        if !self.include_blocked
            && let Some(block) = self.block(manager, update)
        {
            return Some(if block.note.is_empty() {
                "Blocked.".to_owned()
            } else {
                format!("Blocked: {}", block.note)
            });
        }
        let approval = self.approval.as_ref()?;
        let days = approval.days_for(update.category);
        if days == 0
            || approval
                .approved
                .iter()
                .any(|approved| approved.matches(manager, update))
            || approval
                .ready
                .iter()
                .any(|ready| ready.id == update.id && ready.version == update.version)
            || update
                .released_at_unix_ms
                .is_some_and(|released| approval.is_ready(update.category, released))
        {
            return None;
        }
        Some(format!(
            "Waiting: the policy installs it {days} {} after it comes out.",
            if days == 1 { "day" } else { "days" }
        ))
    }
}

/// How often and for how long a signed-in user may postpone the restart
/// after an install; 0 times for not at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartPostpone {
    pub times: u32,
    pub minutes: u32,
}

impl RestartPostpone {
    pub fn is_none(&self) -> bool {
        self.times == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UpdatePackage;

    fn update(id: &str, version: Option<&str>, category: UpdateCategory) -> PendingUpdate {
        PendingUpdate {
            id: id.into(),
            title: id.into(),
            kb: None,
            version: version.map(Into::into),
            current_version: None,
            category,
            severity: None,
            size_bytes: None,
            reboot_required: false,
            released_at_unix_ms: None,
            source: None,
            packages: Vec::new(),
        }
    }

    fn package(name: &str, version: Option<&str>) -> UpdateMatch {
        UpdateMatch::Package {
            package: name.into(),
            version: version.map(Into::into),
        }
        .validated()
        .unwrap()
    }

    #[test]
    fn wildcards_stand_for_any_text() {
        for (pattern, text, expected) in [
            ("openssl", "openssl", true),
            ("openssl", "openssl-libs", false),
            ("openssl*", "openssl", true),
            ("linux-*-generic", "linux-image-6.8.0-45-generic", true),
            ("linux-*-generic", "linux-image-6.8.0-45-lowlatency", false),
            ("*ssl*", "libssl3", true),
            ("a*a", "a", false),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "acb", false),
        ] {
            assert_eq!(wildcard(pattern, text), expected, "{pattern} {text}");
        }
    }

    #[test]
    fn rules_are_checked_and_tidied() {
        for kb in ["5034441", " kb5034441 ", "KB5034441"] {
            assert_eq!(
                UpdateMatch::Kb { kb: kb.into() }.validated(),
                Ok(UpdateMatch::Kb {
                    kb: "KB5034441".into()
                })
            );
        }
        for kb in ["", "KB", "KB12a4567", "KB 1"] {
            assert!(UpdateMatch::Kb { kb: kb.into() }.validated().is_err());
        }
        // Nothing that a package manager's options or files could read as
        // anything but a name.
        for name in ["", "*", "-y", "a b", "a,b", "a\nPin: x", "a;b", "$(a)", "é"] {
            let rule = UpdateMatch::Package {
                package: name.into(),
                version: None,
            };
            assert!(rule.validated().is_err(), "{name}");
        }
        for version in ["*", "1 2", "1,2", "-1"] {
            let rule = UpdateMatch::Package {
                package: "openssl".into(),
                version: Some(version.into()),
            };
            assert!(rule.validated().is_err(), "{version}");
        }
        assert_eq!(
            package(" openssl ", Some(" ")),
            UpdateMatch::Package {
                package: "openssl".into(),
                version: None
            }
        );
        assert!(
            UpdateMatch::Update { update: "*".into() }
                .validated()
                .is_err()
        );
    }

    #[test]
    fn rules_match_what_each_manager_reports() {
        let other = UpdateCategory::Other;
        let apt = update("libc6:i386", Some("2.39-0ubuntu8.4"), other);
        assert!(package("libc6", None).matches(UpdateManager::Apt, &apt));
        assert!(package("libc6", Some("2.39-*")).matches(UpdateManager::Apt, &apt));
        assert!(!package("libc6", Some("2.39")).matches(UpdateManager::Apt, &apt));
        let rpm = update("python3.11.x86_64", Some("1:3.11-2"), other);
        assert!(package("python3.11", Some("1:3.11-2")).matches(UpdateManager::Dnf, &rpm));
        assert!(!package("python3", None).matches(UpdateManager::Dnf, &rpm));
        let mut patch = update("patch:SUSE-2026-1", None, UpdateCategory::Security);
        patch.packages = vec![UpdatePackage {
            name: "openssl-3.x86_64".into(),
            version: "3.0.8-1.2".into(),
        }];
        assert!(package("openssl-3", None).matches(UpdateManager::Zypper, &patch));
        assert!(!package("openssl-3", Some("3.0.9*")).matches(UpdateManager::Zypper, &patch));
        let mut windows = update("0b0c", None, UpdateCategory::Security);
        windows.title = "2026-12 Cumulative Update for Windows 11 (KB5034441)".into();
        windows.kb = Some("KB5034440, KB5034441".into());
        let kb = |kb: &str| UpdateMatch::Kb { kb: kb.into() };
        assert!(kb("KB5034441").matches(UpdateManager::WindowsUpdate, &windows));
        assert!(!kb("KB503444").matches(UpdateManager::WindowsUpdate, &windows));
        assert!(!package("0b0c", None).matches(UpdateManager::WindowsUpdate, &windows));
        let titled = |text: &str| UpdateMatch::Update {
            update: text.into(),
        };
        assert!(titled("0b0c").matches(UpdateManager::WindowsUpdate, &windows));
        assert!(titled("*cumulative update*").matches(UpdateManager::WindowsUpdate, &windows));
        assert!(!titled("cumulative update").matches(UpdateManager::WindowsUpdate, &windows));
    }

    #[test]
    fn blocked_and_new_updates_are_held_back() {
        let day = DAY_MS;
        let now = 100 * day;
        let block = UpdateBlock {
            matching: package("openssl", None),
            note: "Breaks the VPN".into(),
        };
        let mut holds = UpdateHolds {
            blocks: vec![block],
            include_blocked: false,
            approval: Some(UpdateApproval {
                security_days: 2,
                days: 7,
                now_unix_ms: now,
                ready: vec![UpdateVersion {
                    id: "git".into(),
                    version: Some("2".into()),
                }],
                approved: vec![package("curl", None)],
            }),
        };
        let reason = |holds: &UpdateHolds, update: &PendingUpdate| {
            holds.reason(UpdateManager::Apt, update).unwrap_or_default()
        };
        let other = UpdateCategory::Other;
        assert_eq!(
            reason(&holds, &update("openssl", Some("3"), other)),
            "Blocked: Breaks the VPN"
        );
        assert_eq!(reason(&holds, &update("git", Some("2"), other)), "");
        assert_eq!(
            reason(&holds, &update("git", Some("3"), other)),
            "Waiting: the policy installs it 7 days after it comes out.",
            "a newer version than the server knows is new"
        );
        assert_eq!(reason(&holds, &update("curl", Some("9"), other)), "");
        let mut dated = update("vim", Some("1"), UpdateCategory::Security);
        dated.released_at_unix_ms = Some(now - 3 * day);
        assert_eq!(reason(&holds, &dated), "", "security updates wait less");
        dated.category = other;
        assert!(reason(&holds, &dated).starts_with("Waiting"));
        dated.category = UpdateCategory::Definition;
        dated.released_at_unix_ms = Some(now);
        assert_eq!(reason(&holds, &dated), "", "definitions never wait");
        holds.include_blocked = true;
        assert!(
            reason(&holds, &update("openssl", Some("3"), other)).starts_with("Waiting"),
            "an override lifts the block, not the wait"
        );
        holds.approval = None;
        assert_eq!(reason(&holds, &update("openssl", Some("3"), other)), "");
        assert!(UpdateHolds::default().is_none() && !holds.is_none());
    }

    #[test]
    fn rules_serialize_flat() {
        let block = UpdateBlock {
            matching: package("openssl", Some("3.*")),
            note: "why".into(),
        };
        let json = serde_json::to_string(&block).unwrap();
        assert_eq!(
            json,
            r#"{"match":"package","package":"openssl","version":"3.*","note":"why"}"#
        );
        assert_eq!(serde_json::from_str::<UpdateBlock>(&json).unwrap(), block);
    }
}
