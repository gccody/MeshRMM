//! The certificate the server makes itself, for HTTPS before it has one
//! browsers trust.
use std::{fs, io::Write, path::Path};

use anyhow::Context;
use openssl::{
    asn1::Asn1Time,
    bn::{BigNum, MsbOption},
    ec::{EcGroup, EcKey},
    hash::MessageDigest,
    nid::Nid,
    pkey::PKey,
    x509::{
        X509, X509Builder, X509NameBuilder,
        extension::{BasicConstraints, ExtendedKeyUsage, SubjectAlternativeName},
    },
};
use rustls::sign::CertifiedKey;

use crate::storage::create_private;

const FILE: &str = "self-signed.pem";
/// Browsers on Apple's systems refuse a longer-lived certificate outright,
/// instead of offering to go on.
const VALID_DAYS: u32 = 397;
const RENEW_DAYS: u32 = 30;

/// The certificate in the data directory, so that a browser told to accept
/// it isn't asked again after a restart. A new one if it's missing, damaged
/// or about to expire.
pub fn load_or_create(data_dir: &Path) -> anyhow::Result<CertifiedKey> {
    let path = data_dir.join(FILE);
    if let Ok(pem) = fs::read(&path)
        && let Ok(certificate) = super::certified_key(&pem, &pem)
        && lasts(&pem)
    {
        return Ok(certificate);
    }
    let pem = create().context("could not make a certificate")?;
    let _ = fs::remove_file(&path);
    create_private(&path)
        .and_then(|mut file| file.write_all(&pem))
        .with_context(|| format!("could not write {}", path.display()))?;
    super::certified_key(&pem, &pem)
}

fn lasts(pem: &[u8]) -> bool {
    let Ok(certificate) = X509::from_pem(pem) else {
        return false;
    };
    Asn1Time::days_from_now(RENEW_DAYS).is_ok_and(|soon| certificate.not_after() > soon)
}

/// A new certificate and its key, in PEM.
fn create() -> Result<Vec<u8>, openssl::error::ErrorStack> {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "MeshRMM server")?;
    let name = name.build();
    // Firefox refuses two certificates of one issuer with the same number.
    let mut serial = BigNum::new()?;
    serial.rand(127, MsbOption::MAYBE_ZERO, false)?;
    let mut builder = X509Builder::new()?;
    builder.set_version(2)?;
    builder.set_serial_number(&*serial.to_asn1_integer()?)?;
    builder.set_subject_name(&name)?;
    builder.set_issuer_name(&name)?;
    builder.set_pubkey(&key)?;
    builder.set_not_before(&*Asn1Time::days_from_now(0)?)?;
    builder.set_not_after(&*Asn1Time::days_from_now(VALID_DAYS)?)?;
    builder.append_extension(BasicConstraints::new().critical().build()?)?;
    builder.append_extension(ExtendedKeyUsage::new().server_auth().build()?)?;
    let names = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .ip("::1")
        .build(&builder.x509v3_context(None, None))?;
    builder.append_extension(names)?;
    builder.sign(&key, MessageDigest::sha256())?;
    let mut pem = builder.build().to_pem()?;
    pem.extend(key.private_key_to_pem_pkcs8()?);
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_certificate_is_kept_until_it_no_longer_works() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path()).unwrap();
        let again = load_or_create(dir.path()).unwrap();
        assert_eq!(first.cert, again.cert);
        fs::write(dir.path().join(FILE), "damaged").unwrap();
        let replaced = load_or_create(dir.path()).unwrap();
        assert_ne!(first.cert, replaced.cert);
        assert_eq!(load_or_create(dir.path()).unwrap().cert, replaced.cert);
    }
}
