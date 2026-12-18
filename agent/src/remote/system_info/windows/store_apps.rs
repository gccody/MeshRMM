//! Microsoft Store (MSIX and AppX) apps, as Settings' installed apps lists
//! them: the main packages installed for at least one user, without the
//! frameworks, resource packages and optional packages they depend on, and
//! without the packages signed as part of Windows, which Settings hides.
//!
//! The package manager lists every user's packages only to an administrator,
//! which the SYSTEM worker is. A package stays registered, "staged", after
//! its last user removed it, and an update is staged before it replaces the
//! version in use; neither is installed, so neither is listed.
//!
//! The package manager names only the packages registered to the caller,
//! which SYSTEM's are not, so the name comes from the package's manifest,
//! with an `ms-resource:` reference looked up in the package's resources the
//! way Settings does.
use std::path::Path;

use meshrmm_protocol::{Application, ApplicationSource};
use quick_xml::events::Event;
use windows::ApplicationModel::{Package, PackageSignatureKind, PackageVersion};
use windows::Management::Deployment::{PackageInstallState, PackageManager, PackageTypes};
use windows::System::ProcessorArchitecture;
use windows::Win32::UI::Shell::SHLoadIndirectString;
use windows::core::HSTRING;

pub(super) fn list() -> anyhow::Result<Vec<Application>> {
    crate::win32::keep_mta();
    let manager = PackageManager::new()?;
    Ok(listed(&manager)?
        .into_iter()
        .map(|listed| listed.application)
        .collect())
}

/// A package the inventory lists, and how it lists it.
pub(crate) struct Listed {
    /// Such as `Microsoft.BingWeather_4.53.70822.0_x64__8wekyb3d8bbwe`.
    pub(crate) full_name: String,
    /// Such as `Microsoft.BingWeather_8wekyb3d8bbwe`.
    pub(crate) family_name: String,
    /// Signed as part of Windows. Settings hides these, and so does the
    /// inventory.
    pub(crate) system_signed: bool,
    pub(crate) application: Application,
}

/// The packages the inventory lists, as it lists them.
pub(crate) fn listed(manager: &PackageManager) -> windows::core::Result<Vec<Listed>> {
    let mut listed = Vec::new();
    for package in manager.FindPackagesWithPackageTypes(PackageTypes::Main)? {
        let Some(facts) = facts(manager, &package) else {
            continue;
        };
        if let Some(application) = application(&facts) {
            listed.push(Listed {
                system_signed: facts.signature == Some(PackageSignatureKind::System),
                full_name: facts.full_name,
                family_name: facts.family_name,
                application,
            });
        }
    }
    Ok(listed)
}

/// What decides whether a package is listed, and how.
#[derive(Debug, Default)]
struct Facts {
    full_name: String,
    family_name: String,
    /// The package's name, such as `Microsoft.WindowsCalculator`.
    name: String,
    /// The name Settings shows, such as `Windows Calculator`, when it could
    /// be read.
    display_name: Option<String>,
    version: Option<PackageVersion>,
    publisher_display_name: String,
    /// The signing certificate's subject, such as
    /// `CN=Microsoft Corporation, O=Microsoft Corporation, C=US`.
    publisher: String,
    architecture: Option<ProcessorArchitecture>,
    signature: Option<PackageSignatureKind>,
    /// Frameworks, resource packages, bundles and optional packages are
    /// parts of an app, not apps.
    part: bool,
    /// Installed for at least one user, not only staged.
    installed: bool,
    /// When this version's folder was created, which is when it was first
    /// installed on this computer, as Unix milliseconds.
    installed_at: Option<i64>,
}

fn facts(manager: &PackageManager, package: &Package) -> Option<Facts> {
    let id = package.Id().ok()?;
    let full_name = id.FullName().ok()?.to_string();
    let name = id.Name().ok()?.to_string();
    let path = package
        .InstalledPath()
        .ok()
        .map(|path| std::path::PathBuf::from(path.to_os_string()));
    let installed = manager
        .FindUsers(&HSTRING::from(&full_name))
        .is_ok_and(|users| {
            users.into_iter().any(|user| {
                matches!(
                    user.InstallState(),
                    Ok(PackageInstallState::Installed | PackageInstallState::Paused)
                )
            })
        });
    let part = package.IsFramework().unwrap_or(false)
        || package.IsResourcePackage().unwrap_or(false)
        || package.IsBundle().unwrap_or(false)
        || package.IsOptional().unwrap_or(false);
    let signature = package.SignatureKind().ok();
    // Reading the manifest and resources is the slow part; skip it for
    // packages that are not listed anyway.
    let listed = installed && !part && signature != Some(PackageSignatureKind::System);
    let display_name = listed
        .then(|| {
            package
                .DisplayName()
                .ok()
                .and_then(|name| resolved(&name.to_string()).map(str::to_owned))
                .or_else(|| display_name(path.as_deref()?, &name, &full_name))
        })
        .flatten();
    Some(Facts {
        family_name: id
            .FamilyName()
            .map(|name| name.to_string())
            .unwrap_or_default(),
        full_name,
        display_name,
        version: id.Version().ok(),
        publisher_display_name: package
            .PublisherDisplayName()
            .map(|name| name.to_string())
            .unwrap_or_default(),
        publisher: id
            .Publisher()
            .map(|name| name.to_string())
            .unwrap_or_default(),
        architecture: id.Architecture().ok(),
        signature,
        part,
        installed,
        installed_at: path
            .and_then(|path| std::fs::metadata(path).ok()?.created().ok())
            .and_then(super::super::unix_ms),
        name,
    })
}

/// The package's display name from its manifest, looked up in its resources
/// when the manifest refers to them.
fn display_name(path: &Path, name: &str, full_name: &str) -> Option<String> {
    let manifest = std::fs::read_to_string(path.join("AppxManifest.xml")).ok()?;
    let display_name = manifest_display_name(&manifest)?;
    if resolved(&display_name).is_some() {
        return Some(display_name);
    }
    let resources = path.join("resources.pri");
    resource_uris(name, &display_name)
        .into_iter()
        .flat_map(|uri| {
            // The resources file itself, then the package by name, which
            // Windows finds only when it is registered to the caller.
            [
                format!("@{{{}?{uri}}}", resources.display()),
                format!("@{{{full_name}?{uri}}}"),
            ]
        })
        .find_map(|source| load_indirect_string(&source))
}

fn load_indirect_string(source: &str) -> Option<String> {
    let mut buffer = [0u16; 1024];
    // SAFETY: the source is a valid string and the buffer is writable.
    unsafe { SHLoadIndirectString(&HSTRING::from(source), &mut buffer, None) }.ok()?;
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..end]);
    resolved(&text).map(str::to_owned)
}

/// The text of `<Package><Properties><DisplayName>` in an AppX manifest.
fn manifest_display_name(manifest: &str) -> Option<String> {
    const PATH: [&[u8]; 3] = [b"Package", b"Properties", b"DisplayName"];
    let mut reader = quick_xml::Reader::from_str(manifest.trim_start_matches('\u{feff}'));
    let mut depth = 0;
    // How many of `PATH`'s elements the reader is in.
    let mut matched = 0;
    let mut text = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => {
                if matched == depth
                    && matched < PATH.len()
                    && element.local_name().as_ref() == PATH[matched]
                {
                    matched += 1;
                }
                depth += 1;
            }
            Event::End(_) => {
                if matched == PATH.len() && depth == matched {
                    let text = text.trim();
                    return (!text.is_empty()).then(|| text.to_owned());
                }
                if matched == depth {
                    matched -= 1;
                }
                depth -= 1;
            }
            Event::Text(part) if matched == PATH.len() && depth == matched => {
                text.push_str(&part.decode().ok()?);
            }
            Event::CData(part) if matched == PATH.len() && depth == matched => {
                text.push_str(&part.decode().ok()?);
            }
            Event::GeneralRef(reference) if matched == PATH.len() && depth == matched => {
                if let Some(character) = reference.resolve_char_ref().ok()? {
                    text.push(character);
                } else {
                    text.push_str(match &*reference {
                        b"amp" => "&",
                        b"lt" => "<",
                        b"gt" => ">",
                        b"quot" => "\"",
                        b"apos" => "'",
                        _ => return None,
                    });
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// The resource URIs an `ms-resource:` reference in package `name` may mean:
/// a relative one is looked up under `Resources` first, as Windows does.
fn resource_uris(name: &str, reference: &str) -> Vec<String> {
    let reference = reference.trim();
    let Some(rest) = reference
        .get(..12)
        .filter(|scheme| scheme.eq_ignore_ascii_case("ms-resource:"))
        .map(|_| &reference[12..])
    else {
        return Vec::new();
    };
    if rest.starts_with("//") {
        vec![format!("ms-resource:{rest}")]
    } else if rest.starts_with('/') {
        vec![format!("ms-resource://{name}{rest}")]
    } else if rest.is_empty() {
        Vec::new()
    } else {
        vec![
            format!("ms-resource://{name}/Resources/{rest}"),
            format!("ms-resource://{name}/{rest}"),
        ]
    }
}

fn application(facts: &Facts) -> Option<Application> {
    if facts.part || !facts.installed || facts.signature == Some(PackageSignatureKind::System) {
        return None;
    }
    let name = facts
        .display_name
        .as_deref()
        .and_then(resolved)
        .unwrap_or(facts.name.trim());
    if name.is_empty() {
        return None;
    }
    Some(Application {
        name: name.to_owned(),
        version: facts.version.map(|version| {
            format!(
                "{}.{}.{}.{}",
                version.Major, version.Minor, version.Build, version.Revision
            )
        }),
        publisher: resolved(&facts.publisher_display_name)
            .or_else(|| common_name(&facts.publisher))
            .map(str::to_owned),
        architecture: facts.architecture.and_then(architecture).map(str::to_owned),
        installed_at_unix_ms: facts.installed_at,
        user: None,
        source: ApplicationSource::WindowsStore,
    })
}

/// A name that is not empty and not an `ms-resource:` reference left
/// unresolved.
fn resolved(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && !text
            .get(..12)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("ms-resource:")))
    .then_some(text)
}

/// The `CN` of a certificate subject such as
/// `CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, C=US`,
/// unquoted. A package the Store signed has the publisher's Store ID there
/// instead of a name, which is not taken.
fn common_name(subject: &str) -> Option<&str> {
    let mut rest = subject.trim();
    loop {
        let (attribute, value_and_rest) = rest.split_once('=')?;
        let (value, next) = if let Some(quoted) = value_and_rest.trim_start().strip_prefix('"') {
            let end = quoted.find('"')?;
            (
                &quoted[..end],
                quoted[end + 1..]
                    .trim_start()
                    .strip_prefix(',')
                    .unwrap_or(""),
            )
        } else {
            match value_and_rest.split_once(',') {
                Some((value, next)) => (value, next),
                None => (value_and_rest, ""),
            }
        };
        if attribute.trim().eq_ignore_ascii_case("CN") {
            let value = value.trim();
            return (!value.is_empty() && !is_store_publisher_id(value)).then_some(value);
        }
        if next.trim().is_empty() {
            return None;
        }
        rest = next;
    }
}

/// A Store-assigned publisher ID, such as
/// `CN=8F7A1D4E-6C1B-4D2B-9C5D-1E2F3A4B5C6D`.
fn is_store_publisher_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn architecture(architecture: ProcessorArchitecture) -> Option<&'static str> {
    match architecture {
        ProcessorArchitecture::X64 => Some("x86_64"),
        ProcessorArchitecture::Arm64 => Some("arm64"),
        ProcessorArchitecture::X86 | ProcessorArchitecture::X86OnArm64 => Some("x86"),
        ProcessorArchitecture::Arm => Some("arm"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calculator() -> Facts {
        Facts {
            full_name: "Microsoft.WindowsCalculator_11.2607.0.0_x64__8wekyb3d8bbwe".into(),
            family_name: "Microsoft.WindowsCalculator_8wekyb3d8bbwe".into(),
            name: "Microsoft.WindowsCalculator".into(),
            display_name: Some("Windows Calculator".into()),
            version: Some(PackageVersion {
                Major: 11,
                Minor: 2607,
                Build: 0,
                Revision: 0,
            }),
            publisher_display_name: "Microsoft Corporation".into(),
            publisher:
                "CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US"
                    .into(),
            architecture: Some(ProcessorArchitecture::X64),
            signature: Some(PackageSignatureKind::Store),
            part: false,
            installed: true,
            installed_at: Some(1_755_526_400_000),
        }
    }

    #[test]
    fn an_installed_app_is_listed_as_settings_names_it() {
        let application = application(&calculator()).unwrap();
        assert_eq!(application.name, "Windows Calculator");
        assert_eq!(application.version.as_deref(), Some("11.2607.0.0"));
        assert_eq!(
            application.publisher.as_deref(),
            Some("Microsoft Corporation")
        );
        assert_eq!(application.architecture.as_deref(), Some("x86_64"));
        assert_eq!(application.installed_at_unix_ms, Some(1_755_526_400_000));
        assert_eq!(application.source, ApplicationSource::WindowsStore);
    }

    #[test]
    fn parts_staged_packages_and_windows_components_are_left_out() {
        for facts in [
            Facts {
                part: true,
                ..calculator()
            },
            Facts {
                installed: false,
                ..calculator()
            },
            Facts {
                signature: Some(PackageSignatureKind::System),
                ..calculator()
            },
            Facts {
                display_name: None,
                name: " ".into(),
                ..calculator()
            },
        ] {
            assert_eq!(application(&facts), None, "{facts:?}");
        }
        for signature in [
            None,
            Some(PackageSignatureKind::Developer),
            Some(PackageSignatureKind::Enterprise),
            Some(PackageSignatureKind::None),
        ] {
            let facts = Facts {
                signature,
                ..calculator()
            };
            assert!(application(&facts).is_some(), "{facts:?}");
        }
    }

    #[test]
    fn unresolved_names_fall_back_to_the_package_and_its_certificate() {
        let application = application(&Facts {
            display_name: Some("ms-resource:AppName".into()),
            publisher_display_name: "MS-RESOURCE://Publisher/Resources/Name".into(),
            version: None,
            architecture: Some(ProcessorArchitecture::Neutral),
            installed_at: None,
            ..calculator()
        })
        .unwrap();
        assert_eq!(application.name, "Microsoft.WindowsCalculator");
        assert_eq!(
            application.publisher.as_deref(),
            Some("Microsoft Corporation")
        );
        assert_eq!(application.version, None);
        assert_eq!(application.architecture, None);
        assert_eq!(application.installed_at_unix_ms, None);
    }

    #[test]
    fn certificate_subjects_name_the_publisher() {
        assert_eq!(
            common_name("CN=Microsoft Corporation, O=Microsoft Corporation, C=US"),
            Some("Microsoft Corporation")
        );
        assert_eq!(
            common_name("O=\"Contoso, Ltd.\", CN=\"Contoso, Ltd.\", C=US"),
            Some("Contoso, Ltd.")
        );
        assert_eq!(common_name("cn=Fabrikam"), Some("Fabrikam"));
        assert_eq!(common_name("CN=8F7A1D4E-6C1B-4D2B-9C5D-1E2F3A4B5C6D"), None);
        assert_eq!(common_name("O=Contoso, C=US"), None);
        assert_eq!(common_name("CN="), None);
        assert_eq!(common_name(""), None);
        assert_eq!(common_name("CN=\"unterminated"), None);
    }

    #[test]
    fn manifests_name_the_package() {
        let manifest = r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10">
  <Identity Name="Microsoft.MicrosoftSolitaireCollection" Version="4.27.9181.0" />
  <!-- <Properties><DisplayName>Not this</DisplayName></Properties> -->
  <Properties>
    <PublisherDisplayName>Microsoft Studios</PublisherDisplayName>
    <DisplayName> Solitaire &amp; Casual &#71;ames </DisplayName>
    <Logo>Assets\Store.png</Logo>
  </Properties>
  <Applications>
    <Application Id="App">
      <uap:VisualElements DisplayName="ms-resource:AppName" />
      <DisplayName>Not this either</DisplayName>
    </Application>
  </Applications>
</Package>"#;
        assert_eq!(
            manifest_display_name(manifest).as_deref(),
            Some("Solitaire & Casual Games")
        );
        assert_eq!(
            manifest_display_name(
                "\u{feff}<Package><Properties><DisplayName>ms-resource:AppStoreName</DisplayName></Properties></Package>"
            )
            .as_deref(),
            Some("ms-resource:AppStoreName")
        );
        assert_eq!(
            manifest_display_name(
                "<x:Package xmlns:x=\"urn:x\"><x:Properties><x:DisplayName><![CDATA[A < B]]></x:DisplayName></x:Properties></x:Package>"
            )
            .as_deref(),
            Some("A < B")
        );
        for manifest in [
            "<Package><Applications><DisplayName>No</DisplayName></Applications></Package>",
            "<Package><Properties><DisplayName/></Properties></Package>",
            "<Package><Properties><DisplayName>  </DisplayName></Properties></Package>",
            "<Package><Properties><DisplayName>Cut",
            "<Other><Properties><DisplayName>No</DisplayName></Properties></Other>",
            "",
        ] {
            assert_eq!(manifest_display_name(manifest), None, "{manifest}");
        }
    }

    #[test]
    fn resource_references_become_uris_in_the_package() {
        let name = "Microsoft.WindowsCalculator";
        assert_eq!(
            resource_uris(name, "ms-resource:AppStoreName"),
            [
                "ms-resource://Microsoft.WindowsCalculator/Resources/AppStoreName",
                "ms-resource://Microsoft.WindowsCalculator/AppStoreName",
            ]
        );
        assert_eq!(
            resource_uris(name, "ms-resource:Strings/AppName"),
            [
                "ms-resource://Microsoft.WindowsCalculator/Resources/Strings/AppName",
                "ms-resource://Microsoft.WindowsCalculator/Strings/AppName",
            ]
        );
        assert_eq!(
            resource_uris(name, "ms-resource:/Strings/AppName"),
            ["ms-resource://Microsoft.WindowsCalculator/Strings/AppName"]
        );
        assert_eq!(
            resource_uris(name, "MS-RESOURCE://Other.Package/Resources/AppName"),
            ["ms-resource://Other.Package/Resources/AppName"]
        );
        assert!(resource_uris(name, "ms-resource:").is_empty());
        assert!(resource_uris(name, "Calculator").is_empty());
        assert!(resource_uris(name, "ms-res").is_empty());
    }

    /// Prints the Store apps this computer lists: run as SYSTEM to see what
    /// the Agent's snapshot holds.
    #[test]
    #[ignore = "prints this computer's Store apps; run as SYSTEM"]
    fn print_store_apps() {
        let started = std::time::Instant::now();
        let applications = list().unwrap();
        for application in &applications {
            println!("{application:?}");
        }
        println!(
            "{} Store apps in {:?}",
            applications.len(),
            started.elapsed()
        );
    }
}
