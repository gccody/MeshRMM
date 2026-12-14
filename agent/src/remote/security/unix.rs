//! What macOS and Linux share: finding antivirus and endpoint protection
//! products by their running processes.
use std::collections::BTreeSet;

use meshrmm_protocol::AntivirusProduct;

/// Endpoint protection products found by a process of theirs, by the name
/// the product goes by. Neither macOS nor Linux keeps a register of them, as
/// Windows' Security Center does, so the Agent knows the common ones; one
/// that runs counts as on, and since none says whether it scans files as
/// they open, real-time protection is left unknown.
const KNOWN_PRODUCTS: &[(&str, &[&str])] = &[
    ("CrowdStrike Falcon", &["falcond", "falcon-sensor"]),
    ("SentinelOne", &["sentineld", "s1-agent"]),
    ("Microsoft Defender for Endpoint", &["wdavdaemon"]),
    (
        "Sophos",
        &["SophosScanD", "sophos_threat_detector", "sophosd"],
    ),
    ("ESET", &["esets_daemon", "ERAAgent", "oaeventd"]),
    ("Trend Micro", &["ds_agent", "iCoreService"]),
    ("Bitdefender", &["bdsec_daemon", "BDLDaemon", "bdepsecd"]),
    ("Malwarebytes", &["RTProtectionDaemon"]),
    ("Cortex XDR", &["traps_pmd", "pmd"]),
    ("Carbon Black", &["cbagentd", "cbdaemon"]),
    ("Elastic Defend", &["elastic-endpoint"]),
];

/// The known products of which a process runs, given the running processes'
/// names.
pub(super) fn running_products(names: &BTreeSet<String>) -> Vec<AntivirusProduct> {
    KNOWN_PRODUCTS
        .iter()
        .filter(|(_, processes)| processes.iter().any(|process| names.contains(*process)))
        .map(|(name, _)| AntivirusProduct {
            name: (*name).to_owned(),
            enabled: true,
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_are_found_by_their_processes() {
        let names = ["bash", "falcond", "sshd"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let found = running_products(&names);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "CrowdStrike Falcon");
        assert!(found[0].protects());
        assert!(running_products(&BTreeSet::new()).is_empty());
    }
}
