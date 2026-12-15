//! The domain a Linux computer joined, from the configuration the joining
//! tools write: SSSD's, which realmd and FreeIPA's client set up, and
//! Samba's, for a winbind member; and otherwise Samba's workgroup.
use std::collections::HashMap;
use std::path::Path;

const SSSD_CONF: &str = "/etc/sssd/sssd.conf";
/// Snippets SSSD reads after its main file, in name order.
const SSSD_CONF_D: &str = "/etc/sssd/conf.d";
const SMB_CONF: &str = "/etc/samba/smb.conf";

/// An INI file's values by section and key, as SSSD and Samba read them.
type Ini = HashMap<String, HashMap<String, String>>;

/// The domain the computer joined, or the workgroup Samba names when it
/// joined none, as Windows reports either.
pub(super) fn collect() -> (Option<String>, Option<String>) {
    let mut sssd = Ini::new();
    if let Ok(text) = std::fs::read_to_string(SSSD_CONF) {
        parse_ini(&text, false, &mut sssd);
        let mut snippets: Vec<_> = std::fs::read_dir(SSSD_CONF_D)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "conf")
                    && !path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .collect();
        snippets.sort();
        for snippet in snippets {
            if let Ok(text) = std::fs::read_to_string(&snippet) {
                parse_ini(&text, false, &mut sssd);
            }
        }
    }
    let mut samba = Ini::new();
    if Path::new(SMB_CONF).is_file()
        && let Ok(text) = std::fs::read_to_string(SMB_CONF)
    {
        parse_ini(&text, true, &mut samba);
    }
    join(&sssd, &samba)
}

/// The domain from SSSD, then Samba; Samba's workgroup without either.
fn join(sssd: &Ini, samba: &Ini) -> (Option<String>, Option<String>) {
    if let Some(domain) = sssd_domain(sssd) {
        return (Some(domain), None);
    }
    samba_join(samba)
}

/// The first Active Directory or FreeIPA domain SSSD serves: those its
/// `domains` option names in order, or without it those enabled in their
/// own section. LDAP and local domains are directories, not joins.
fn sssd_domain(sssd: &Ini) -> Option<String> {
    let names: Vec<String> = match sssd.get("sssd").and_then(|section| section.get("domains")) {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        None => {
            let mut enabled: Vec<String> = sssd
                .iter()
                .filter(|(_, section)| section.get("enabled").is_some_and(|value| truthy(value)))
                .filter_map(|(name, _)| name.strip_prefix("domain/").map(str::to_owned))
                .collect();
            enabled.sort();
            enabled
        }
    };
    names.iter().find_map(|name| {
        let section = sssd.get(&format!("domain/{name}"))?;
        let explicit = match section.get("id_provider").map(String::as_str) {
            Some("ad") => section.get("ad_domain"),
            Some("ipa") => section.get("ipa_domain"),
            _ => return None,
        };
        Some(
            explicit
                .filter(|domain| !domain.is_empty())
                .unwrap_or(name)
                .clone(),
        )
    })
}

/// A winbind member's domain: an Active Directory member's realm as a DNS
/// name, or an NT4-style member's workgroup. Any other server's workgroup
/// is a workgroup.
fn samba_join(samba: &Ini) -> (Option<String>, Option<String>) {
    let Some(global) = samba.get("global") else {
        return (None, None);
    };
    let value = |key: &str| global.get(key).filter(|value| !value.is_empty());
    let workgroup = value("workgroup").cloned();
    match value("security").map(|security| security.to_ascii_lowercase()) {
        Some(security) if security == "ads" => (
            value("realm")
                .map(|realm| realm.to_ascii_lowercase())
                .or(workgroup),
            None,
        ),
        Some(security) if security == "domain" => (workgroup, None),
        _ => (None, workgroup),
    }
}

/// Reads `[section]` headers and `key = value` lines, skipping `#` and `;`
/// comments, into `ini`, where later values replace earlier ones. Samba
/// ignores case and spaces in its section and key names; SSSD does not.
fn parse_ini(text: &str, samba: bool, ini: &mut Ini) {
    let normalize = |name: &str| {
        if samba {
            name.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase()
        } else {
            name.trim().to_owned()
        }
    };
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            section = normalize(name);
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            ini.entry(section.clone())
                .or_default()
                .insert(normalize(key), value.trim().to_owned());
        }
    }
}

/// SSSD's booleans.
fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sssd(text: &str) -> Ini {
        let mut ini = Ini::new();
        parse_ini(text, false, &mut ini);
        ini
    }

    fn samba(text: &str) -> Ini {
        let mut ini = Ini::new();
        parse_ini(text, true, &mut ini);
        ini
    }

    #[test]
    fn realmd_active_directory_joins_name_their_domain() {
        // What `realm join` writes.
        let conf = sssd(
            "[sssd]\n\
domains = corp.example.com\n\
config_file_version = 2\n\
services = nss, pam\n\
\n\
[domain/corp.example.com]\n\
default_shell = /bin/bash\n\
krb5_store_password_if_offline = True\n\
cache_credentials = True\n\
krb5_realm = CORP.EXAMPLE.COM\n\
realmd_tags = manages-system joined-with-adcli\n\
id_provider = ad\n\
fallback_homedir = /home/%u@%d\n\
ad_domain = corp.example.com\n\
use_fully_qualified_names = True\n\
ldap_id_mapping = True\n\
access_provider = ad\n",
        );
        assert_eq!(
            join(&conf, &Ini::new()),
            (Some("corp.example.com".into()), None)
        );
    }

    #[test]
    fn sssd_domains_need_a_joining_provider() {
        let conf = sssd(
            "[sssd]\ndomains = LDAP, ipa.example.org\n\
[domain/LDAP]\nid_provider = ldap\n\
[domain/ipa.example.org]\nid_provider = ipa\nipa_domain = ipa.example.org\n",
        );
        assert_eq!(sssd_domain(&conf).as_deref(), Some("ipa.example.org"));
        // Without ad_domain, the section's name is the domain.
        let conf =
            sssd("[sssd]\ndomains = ad.example.net\n[domain/ad.example.net]\nid_provider = ad\n");
        assert_eq!(sssd_domain(&conf).as_deref(), Some("ad.example.net"));
        let conf = sssd("[sssd]\ndomains = LDAP\n[domain/LDAP]\nid_provider = ldap\n");
        assert_eq!(sssd_domain(&conf), None);
        // A domain not listed and not enabled isn't served.
        let conf = sssd("[sssd]\nservices = nss\n[domain/old.example.com]\nid_provider = ad\n");
        assert_eq!(sssd_domain(&conf), None);
        let conf = sssd("[domain/new.example.com]\nid_provider = ad\nenabled = true\n");
        assert_eq!(sssd_domain(&conf).as_deref(), Some("new.example.com"));
    }

    #[test]
    fn later_sssd_snippets_replace_values() {
        let mut conf =
            sssd("[sssd]\ndomains = a.example.com\n[domain/a.example.com]\nid_provider = ldap\n");
        parse_ini(
            "# conf.d/10-ad.conf\n[domain/a.example.com]\nid_provider = ad\n",
            false,
            &mut conf,
        );
        assert_eq!(sssd_domain(&conf).as_deref(), Some("a.example.com"));
    }

    #[test]
    fn samba_members_and_workgroups() {
        let ads = samba(
            "[global]\n   workgroup = CORP\n   Security = ADS\n   realm = CORP.EXAMPLE.COM\n   winbind use default domain = yes\n[homes]\n   browseable = no\n",
        );
        assert_eq!(
            join(&Ini::new(), &ads),
            (Some("corp.example.com".into()), None)
        );
        let nt4 = samba("[global]\nwork group = OFFICE\nsecurity = domain\n");
        assert_eq!(samba_join(&nt4), (Some("OFFICE".into()), None));
        let standalone = samba(
            "; Debian's default\n[global]\n   workgroup = WORKGROUP\n   server string = %h server\n",
        );
        assert_eq!(samba_join(&standalone), (None, Some("WORKGROUP".into())));
        assert_eq!(
            samba_join(&samba("[printers]\npath = /var/spool\n")),
            (None, None)
        );
        // SSSD's domain wins over Samba's workgroup on a computer with both.
        let conf = sssd(
            "[sssd]\ndomains = corp.example.com\n[domain/corp.example.com]\nid_provider = ad\n",
        );
        assert_eq!(
            join(&conf, &standalone),
            (Some("corp.example.com".into()), None)
        );
    }
}
