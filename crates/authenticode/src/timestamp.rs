//! RFC 3161 timestamps of a signature, which keep it valid after its
//! certificate expires. Authenticode timestamps the signature value: the
//! request's message imprint is its SHA-256 digest.
//!
//! The server sends [`request`] to a timestamp authority (as
//! `application/timestamp-query`) and passes the answer to [`token`], which
//! checks that the authority signed it, and that the authority's
//! certificate chains to one of the roots the server trusts for timestamps,
//! such as [`DIGICERT_ROOT`] and [`MICROSOFT_ROOT`]. A token from anyone
//! else, such as one between the server and the authority, would be kept in
//! every signed build, and Windows would refuse them all. Windows still
//! checks the chain as it does, with its revocation and validity.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::cms::{Hash, SignedData, SignerInfo};
use crate::der::{self, Reader};
use crate::x509::{self, Certificate};
use crate::{Error, oid};

/// DigiCert Trusted Root G4, DER, the root of DigiCert's time-stamping
/// service (`http://timestamp.digicert.com`), which Windows trusts. SHA-256
/// fingerprint 552F7BDCF1A7AF9E6CE672017F4F12ABF77240C78E761AC203D1D9D20AC89988.
pub const DIGICERT_ROOT: &[u8] = include_bytes!("timestamp/digicert-trusted-root-g4.der");
/// Microsoft Identity Verification Root Certificate Authority 2020, DER, the
/// root of Azure Trusted Signing's time-stamping service
/// (`http://timestamp.acs.microsoft.com`), which Windows trusts. SHA-256
/// fingerprint 5367F20C7ADE0E2BCA790915056D086B720C33C1FA2A2661ACF787E3292E1270.
pub const MICROSOFT_ROOT: &[u8] =
    include_bytes!("timestamp/microsoft-identity-verification-root-2020.der");
/// How many certificate authorities a timestamp's chain may have between its
/// authority's certificate and the root.
const MAX_INTERMEDIATES: usize = 4;

/// The media type of a request.
pub const REQUEST_TYPE: &str = "application/timestamp-query";
/// The media type of an answer.
pub const RESPONSE_TYPE: &str = "application/timestamp-reply";
/// How far a timestamp's time may be from the clock of the computer that
/// asked for it. An authority dates a request when it gets it, so anything
/// further off is an authority or a clock gone wrong.
pub const MAX_CLOCK_DIFFERENCE: Duration = Duration::from_secs(24 * 60 * 60);

/// A TimeStampReq for `signature`, with `nonce`, asking for the authority's
/// certificate.
pub fn request(signature: &[u8], nonce: u64) -> Vec<u8> {
    der::sequence(&[
        &der::small_integer(1),
        &message_imprint(signature),
        &der::small_integer(nonce),
        &[der::BOOLEAN, 1, 0xff],
    ])
}

fn message_imprint(signature: &[u8]) -> Vec<u8> {
    der::sequence(&[
        &der::algorithm_with_null(oid::SHA256),
        &der::tlv(der::OCTET_STRING, &Sha256::digest(signature)),
    ])
}

/// A timestamp token an authority granted.
#[derive(Clone, Debug)]
pub struct Token {
    /// The TimeStampToken, for [`crate::ToBeSigned::finish`].
    pub der: Vec<u8>,
    /// When the authority says the signature existed, as it wrote it
    /// (`YYYYMMDDhhmmss[.s]Z`).
    pub time: String,
    /// The authority's name, from its certificate.
    pub authority: String,
    /// The name of the root, one of those trusted, that the authority's
    /// certificate chains to.
    pub root: String,
}

/// The token in the TimeStampResp `response`, once it's checked to be a
/// timestamp of `signature` answering the request with `nonce`, signed by a
/// time-stamping authority's certificate it includes, which names that
/// certificate in a signed attribute, and dated within
/// [`MAX_CLOCK_DIFFERENCE`] of `now`. The authority's certificate must chain
/// to one of `roots`, DER certificates, through certificate authorities the
/// token includes, each signing the next and allowed to sign certificates
/// for time stamping.
pub fn token(
    response: &[u8],
    signature: &[u8],
    nonce: u64,
    now: SystemTime,
    roots: &[Vec<u8>],
) -> Result<Token, Error> {
    let not_der = |_| Error::Timestamp("the timestamp authority's answer is not DER".to_owned());
    let mut outer = Reader::new(response, 0);
    let mut fields = outer.expect(der::SEQUENCE).map_err(not_der)?.contents();
    outer.finish().map_err(not_der)?;
    let mut status = fields.expect(der::SEQUENCE).map_err(not_der)?.contents();
    let granted = status.small_integer().map_err(not_der)?;
    // 0 is granted, 1 granted with modifications.
    if granted > 1 {
        let text = status
            .optional(der::SEQUENCE)
            .ok()
            .flatten()
            .and_then(|texts| {
                let mut texts = texts.contents();
                texts.expect(der::UTF8_STRING).ok()
            })
            .map(|text| String::from_utf8_lossy(text.value).into_owned())
            .unwrap_or_default();
        return Err(Error::Timestamp(format!(
            "the timestamp authority refused the request (status {granted}{}{text})",
            if text.is_empty() { "" } else { ": " }
        )));
    }
    let token = fields.expect(der::SEQUENCE).map_err(not_der)?;
    fields.finish().map_err(not_der)?;
    check(token.raw, signature, nonce, now, roots).map_err(|error| {
        Error::Timestamp(match error {
            Error::Timestamp(reason) => reason,
            Error::Malformed(reason) => format!("the timestamp is malformed: {reason}"),
            Error::BadSignature(reason) => {
                format!("the timestamp's signature is not valid: {reason}")
            }
            Error::Unsupported(what) => {
                format!("the timestamp uses {what}, which MeshRMM does not support")
            }
            other => format!("the timestamp is not valid: {other}"),
        })
    })
}

/// Checks the TimeStampToken `token`; see [`token`].
fn check(
    token: &[u8],
    signature: &[u8],
    nonce: u64,
    now: SystemTime,
    roots: &[Vec<u8>],
) -> Result<Token, Error> {
    let roots = roots
        .iter()
        .map(|root| Certificate::parse(root))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            Error::Timestamp("a root certificate trusted for timestamps can't be read".to_owned())
        })?;
    let signed_data = SignedData::parse(token, 0)?;
    if signed_data.content_type != oid::TST_INFO {
        return Err(Error::Timestamp(
            "the timestamp holds no TSTInfo".to_owned(),
        ));
    }
    let tst_info = signed_data.content.expect_tag(der::OCTET_STRING)?.value;
    let authority = signed_data.verify(tst_info)?;
    if !authority.stamps_time() {
        return Err(Error::Timestamp(format!(
            "the timestamp's signer, {}, is not a time-stamping authority: its certificate's extended key usage isn't critical time stamping",
            authority.subject_name()
        )));
    }
    check_signing_certificate(&signed_data.signer, authority.raw)?;
    let root = chain_root(&authority, &signed_data.certificates, &roots)?;

    let mut info = der::single(tst_info)?.expect_tag(der::SEQUENCE)?.contents();
    info.small_integer()?;
    info.expect(der::OID)?; // policy
    let mut imprint = info.expect(der::SEQUENCE)?.contents();
    let algorithm = imprint.algorithm()?;
    let hashed = imprint.expect(der::OCTET_STRING)?.value;
    imprint.finish()?;
    if algorithm != oid::SHA256 || hashed != Sha256::digest(signature).as_slice() {
        return Err(Error::Timestamp(
            "the timestamp is of something other than this signature".to_owned(),
        ));
    }
    info.expect(der::INTEGER)?; // serialNumber
    let time = info.expect(der::GENERALIZED_TIME)?.value;
    info.optional(der::SEQUENCE)?; // accuracy
    info.optional(der::BOOLEAN)?; // ordering
    let answered = info
        .optional(der::INTEGER)?
        .map(|nonce| Reader::new(nonce.raw, 0).small_integer())
        .transpose()?;
    if answered != Some(nonce) {
        return Err(Error::Timestamp(
            "the timestamp does not answer this request".to_owned(),
        ));
    }
    let time = String::from_utf8_lossy(time).into_owned();
    let stamped = generalized_time(&time).ok_or_else(|| {
        Error::Timestamp(format!("the timestamp's time {time:?} is not a valid time"))
    })?;
    let now = seconds(now);
    if stamped.abs_diff(now) > MAX_CLOCK_DIFFERENCE.as_secs() {
        return Err(Error::Timestamp(format!(
            "the timestamp's time, {time}, is more than a day from this computer's clock, {}; check the clock, or the time-stamping service",
            generalized(now)
        )));
    }
    Ok(Token {
        der: token.to_vec(),
        time,
        authority: authority.subject_name(),
        root: root.subject_name(),
    })
}

/// Checks that the signer's ESS signing certificate attributes name the
/// certificate it signed with, `certificate`, by its hash: RFC 3161 has an
/// authority include one (RFC 5816 the second version), so the signer's
/// certificate can't be swapped for another with its key.
fn check_signing_certificate(signer: &SignerInfo<'_>, certificate: &[u8]) -> Result<(), Error> {
    let other = || {
        Error::Timestamp(
            "the timestamp's signed attributes name another certificate than its signer's"
                .to_owned(),
        )
    };
    let mut named = false;
    // SigningCertificateV2 { certs SEQUENCE OF ESSCertIDv2 { hashAlgorithm DEFAULT SHA-256,
    // certHash, issuerSerial OPTIONAL }, policies OPTIONAL }: the first names the signer's.
    if let Some(value) = signer.attribute(oid::SIGNING_CERTIFICATE_V2)? {
        let mut first = first_certificate_id(value)?;
        let hash = match first.peek_tag() {
            Some(der::SEQUENCE) => Hash::of(first.algorithm()?)?,
            _ => Hash::Sha256,
        };
        if hash.digest(certificate) != first.expect(der::OCTET_STRING)?.value {
            return Err(other());
        }
        named = true;
    }
    // SigningCertificate, its first version: the same with SHA-1 hashes only.
    if let Some(value) = signer.attribute(oid::SIGNING_CERTIFICATE)? {
        let mut first = first_certificate_id(value)?;
        let sha1 = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, certificate);
        if sha1.as_ref() != first.expect(der::OCTET_STRING)?.value {
            return Err(other());
        }
        named = true;
    }
    if !named {
        return Err(Error::Timestamp(
            "the timestamp's signed attributes don't name its signer's certificate".to_owned(),
        ));
    }
    Ok(())
}

/// The fields of the first certificate ID in a SigningCertificate(V2) value.
fn first_certificate_id(value: der::Tlv<'_>) -> Result<Reader<'_>, Error> {
    let mut fields = value.expect_tag(der::SEQUENCE)?.contents();
    let mut ids = fields.expect(der::SEQUENCE)?.contents();
    Ok(ids.expect(der::SEQUENCE)?.contents())
}

/// The root among `roots` that the timestamp authority's certificate
/// `authority` chains to through `certificates`, the token's.
fn chain_root<'r>(
    authority: &Certificate<'_>,
    certificates: &[&[u8]],
    roots: &'r [Certificate<'r>],
) -> Result<&'r Certificate<'r>, Error> {
    // A certificate this crate can't read can't be checked, so it can't be in the chain.
    let authorities = certificates
        .iter()
        .filter_map(|raw| Certificate::parse(raw).ok())
        .filter(Certificate::may_stamp_time)
        .collect::<Vec<_>>();
    if let Some(root) = issuing_root(authority, &authorities, roots, 0) {
        return Ok(root);
    }
    // Say where the chain stops, for whoever has to trust the service's root.
    let mut top = authority;
    for _ in 0..=MAX_INTERMEDIATES {
        match authorities
            .iter()
            .find(|issuer| issuer.raw != top.raw && top.check_issued_by(issuer).is_ok())
        {
            Some(issuer) => top = issuer,
            None => break,
        }
    }
    Err(Error::Timestamp(format!(
        "the timestamp's authority, {}, isn't vouched for by a root trusted for timestamps: its certificate chain leads to {}, and no trusted root by that name signed it",
        authority.subject_name(),
        x509::name(top.issuer).unwrap_or_else(|| "an unnamed issuer".to_owned())
    )))
}

/// The root among `roots` that issued `certificate`, or one of the
/// `authorities` that leads to one, with at most [`MAX_INTERMEDIATES`] from
/// here, `depth` deep.
fn issuing_root<'r>(
    certificate: &Certificate<'_>,
    authorities: &[Certificate<'_>],
    roots: &'r [Certificate<'r>],
    depth: usize,
) -> Option<&'r Certificate<'r>> {
    let root = roots.iter().find(|root| {
        root.may_stamp_time()
            && (root.raw == certificate.raw || certificate.check_issued_by(root).is_ok())
    });
    if root.is_some() || depth == MAX_INTERMEDIATES {
        return root;
    }
    authorities
        .iter()
        .filter(|issuer| {
            issuer.raw != certificate.raw && certificate.check_issued_by(issuer).is_ok()
        })
        .find_map(|issuer| issuing_root(issuer, authorities, roots, depth + 1))
}

/// Seconds since the Unix epoch, negative before it.
fn seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |s| -s),
    }
}

/// The time the GeneralizedTime `text` (`YYYYMMDDhhmmss[.s]Z`) names, in
/// seconds since the Unix epoch.
fn generalized_time(text: &str) -> Option<i64> {
    let (whole, rest) = text.split_at_checked(14)?;
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = |start: usize, end: usize| whole[start..end].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(4, 6)?, number(6, 8)?);
    let (hour, minute, second) = (number(8, 10)?, number(10, 12)?, number(12, 14)?);
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            &fraction[digits..]
        }
        None => rest,
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    let valid = zone == "Z"
        && (1..=days_in_month).contains(&day)
        && hour < 24
        && minute < 60
        // A leap second.
        && second <= 60;
    valid.then(|| days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// `seconds` since the Unix epoch as a GeneralizedTime.
pub(crate) fn generalized(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let second = seconds.rem_euclid(86_400);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}Z",
        second / 3600,
        second % 3600 / 60,
        second % 60
    )
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, Algorithm, Chain, Named, Stamp, Usage};

    fn stamped(stamp: &Stamp) -> Result<Token, Error> {
        let request = request(b"signature", 42);
        token(
            &testing::timestamp_response_with(&request, stamp),
            b"signature",
            42,
            SystemTime::now(),
            &[testing::timestamp_root()],
        )
    }

    fn refused(stamp: &Stamp, reason: &str) {
        let error = stamped(stamp).unwrap_err().to_string();
        assert!(error.contains(reason), "{stamp:?}: {error}");
    }

    #[test]
    fn accepts_the_token_for_this_signature_and_nonce() {
        let request = request(b"signature", 42);
        let response = testing::timestamp_response(&request);
        let now = SystemTime::now();
        let roots = [testing::timestamp_root()];
        let token = token(&response, b"signature", 42, now, &roots).unwrap();
        assert!(
            generalized_time(&token.time)
                .unwrap()
                .abs_diff(seconds(now))
                < 60
        );
        assert_eq!(token.authority, "MeshRMM test timestamps");
        assert_eq!(token.root, "MeshRMM test timestamp root");
        assert!(super::token(&response, b"another", 42, now, &roots).is_err());
        assert!(super::token(&response, b"signature", 43, now, &roots).is_err());
    }

    #[test]
    fn reports_a_refusal() {
        // status 2 (rejection) with a reason.
        let response = der::sequence(&[&der::sequence(&[
            &der::small_integer(2),
            &der::sequence(&[&der::tlv(der::UTF8_STRING, b"bad request")]),
        ])]);
        let now = SystemTime::now();
        let roots = [testing::timestamp_root()];
        let error = token(&response, b"signature", 1, now, &roots)
            .unwrap_err()
            .to_string();
        assert!(error.contains("status 2: bad request"), "{error}");
        assert!(token(b"<html>", b"signature", 1, now, &roots).is_err());
    }

    #[test]
    fn only_a_time_stamping_authority_s_signature_dates_a_signature() {
        stamped(&Stamp::default()).unwrap();
        stamped(&Stamp {
            algorithm: Algorithm::P384Sha384,
            ..Stamp::default()
        })
        .unwrap();
        // A token nobody signed, as anyone between the server and the
        // authority could make up.
        refused(
            &Stamp {
                unsigned: true,
                ..Stamp::default()
            },
            "the timestamp is malformed",
        );
        // Signed with a key that isn't its certificate's.
        refused(
            &Stamp {
                other_key: true,
                ..Stamp::default()
            },
            "signer's signature does not verify",
        );
        // Without the authority's certificate.
        refused(
            &Stamp {
                certificate: false,
                ..Stamp::default()
            },
            "does not include the signer's certificate",
        );
        // The TSTInfo changed after the authority signed it.
        refused(
            &Stamp {
                changed_after_signing: true,
                ..Stamp::default()
            },
            "do not match the signed content",
        );
        // Signed attributes that call it something other than a TSTInfo.
        refused(
            &Stamp {
                content_type_attribute: oid::DATA,
                ..Stamp::default()
            },
            "name another content type",
        );
        // Content that isn't a TSTInfo at all.
        refused(
            &Stamp {
                content_type: oid::DATA,
                ..Stamp::default()
            },
            "holds no TSTInfo",
        );
        // A second signer.
        refused(
            &Stamp {
                second_signer: true,
                ..Stamp::default()
            },
            "more than one signer",
        );
        // Signers that aren't time-stamping authorities, as RFC 3161 has
        // them.
        for usage in [Usage::NotCritical, Usage::CodeSigning, Usage::None] {
            refused(
                &Stamp {
                    usage,
                    ..Stamp::default()
                },
                "is not a time-stamping authority",
            );
        }
    }

    #[test]
    fn only_an_authority_a_trusted_root_vouches_for_dates_a_signature() {
        let chained = |chain: Chain| Stamp {
            chain,
            ..Stamp::default()
        };
        for stamp in [
            chained(Chain::Root),
            chained(Chain::Intermediate),
            Stamp {
                algorithm: Algorithm::P384Sha384,
                ..chained(Chain::Intermediate)
            },
        ] {
            assert_eq!(stamped(&stamp).unwrap().root, "MeshRMM test timestamp root");
        }
        let untrusted = "isn't vouched for by a root trusted for timestamps";
        // A chain that stops short of the root.
        refused(
            &chained(Chain::MissingIntermediate),
            "chain leads to MeshRMM test timestamp CA, and no trusted root by that name signed it",
        );
        // A root nobody trusts, which the token includes.
        refused(
            &chained(Chain::OtherRoot),
            "chain leads to Someone else's timestamp root, and no trusted root",
        );
        // A root named as the trusted one is, with another key: what anyone
        // between the server and the authority could make.
        refused(
            &chained(Chain::ForgedRoot),
            "chain leads to MeshRMM test timestamp root, and no trusted root by that name signed it",
        );
        // Intermediates that may not issue a time-stamping authority's
        // certificate.
        for chain in [
            Chain::NotAuthority,
            Chain::NoCertificateSigning,
            Chain::CodeSigningIntermediate,
        ] {
            refused(&chained(chain), untrusted);
        }

        // With no root trusted, or only another, nothing is.
        let request = request(b"signature", 42);
        let response = testing::timestamp_response(&request);
        let now = SystemTime::now();
        for roots in [
            vec![],
            vec![DIGICERT_ROOT.to_vec(), MICROSOFT_ROOT.to_vec()],
        ] {
            let error = token(&response, b"signature", 42, now, &roots)
                .unwrap_err()
                .to_string();
            assert!(error.contains(untrusted), "{error}");
        }
        let error = token(
            &response,
            b"signature",
            42,
            now,
            &[b"not a certificate".to_vec()],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("can't be read"), "{error}");
    }

    #[test]
    fn a_trusted_root_must_allow_time_stamping() {
        use rcgen::ExtendedKeyUsagePurpose as Purpose;
        let name = |params: &mut rcgen::CertificateParams, name: &str| {
            params.distinguished_name = rcgen::DistinguishedName::new();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, name);
        };
        for (usages, trusted) in [
            (vec![], true),
            (vec![Purpose::TimeStamping], true),
            (vec![Purpose::Any], true),
            (vec![Purpose::CodeSigning], false),
        ] {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            name(&mut params, "A root");
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
            params.extended_key_usages = usages.clone();
            let key = rcgen::KeyPair::generate().unwrap();
            let root = params.self_signed(&key).unwrap().der().to_vec();
            let issuer = rcgen::Issuer::new(params, key);
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            name(&mut params, "A timestamp authority");
            let authority = params
                .signed_by(&rcgen::KeyPair::generate().unwrap(), &issuer)
                .unwrap()
                .der()
                .to_vec();
            let roots = [Certificate::parse(&root).unwrap()];
            let authority = Certificate::parse(&authority).unwrap();
            assert_eq!(
                chain_root(&authority, &[], &roots).is_ok(),
                trusted,
                "{usages:?}"
            );
        }
    }

    #[test]
    fn the_authority_names_its_certificate() {
        let named = |named: Named| Stamp {
            named,
            ..Stamp::default()
        };
        for kind in [Named::V2, Named::V2Sha512, Named::V1, Named::Both] {
            stamped(&named(kind)).unwrap();
        }
        refused(
            &named(Named::Neither),
            "don't name its signer's certificate",
        );
        for kind in [Named::Other, Named::OtherV1] {
            refused(&named(kind), "name another certificate than its signer's");
        }
    }

    /// What `openssl ts -query -data testdata/timestamped.bin -sha256 -cert`
    /// sent DigiCert's and Microsoft's services on 2026-12-17.
    const REAL_NONCE: u64 = 0x0D08_8627_A4D1_2E20;
    const REAL_SIGNATURE: &[u8] = include_bytes!("../testdata/timestamped.bin");

    #[test]
    fn accepts_the_default_services_tokens() {
        let at = |seconds: u64| UNIX_EPOCH + Duration::from_secs(seconds);
        let bundled = [DIGICERT_ROOT.to_vec(), MICROSOFT_ROOT.to_vec()];
        for (response, time, authority, root, only) in [
            (
                &include_bytes!("../testdata/digicert.tsr")[..],
                1_797_539_174,
                "DigiCert SHA256 RSA4096 Timestamp Responder 2026 1",
                "DigiCert Trusted Root G4",
                DIGICERT_ROOT,
            ),
            (
                &include_bytes!("../testdata/microsoft.tsr")[..],
                1_797_539_176,
                "Microsoft Public RSA Time Stamping Authority",
                "Microsoft Identity Verification Root Certificate Authority 2020",
                MICROSOFT_ROOT,
            ),
        ] {
            let dated = token(response, REAL_SIGNATURE, REAL_NONCE, at(time), &bundled).unwrap();
            assert_eq!(generalized_time(&dated.time), Some(time as i64));
            assert_eq!(
                (dated.authority.as_str(), dated.root.as_str()),
                (authority, root)
            );
            token(
                response,
                REAL_SIGNATURE,
                REAL_NONCE,
                at(time),
                &[only.to_vec()],
            )
            .unwrap();
            let other = if only == DIGICERT_ROOT {
                MICROSOFT_ROOT
            } else {
                DIGICERT_ROOT
            };
            let error = token(
                response,
                REAL_SIGNATURE,
                REAL_NONCE,
                at(time),
                &[other.to_vec()],
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("isn't vouched for"), "{error}");
        }
    }

    #[test]
    fn bundles_the_roots_its_documentation_names() {
        for (root, fingerprint) in [
            (
                DIGICERT_ROOT,
                "552f7bdcf1a7af9e6ce672017f4f12abf77240c78e761ac203d1d9d20ac89988",
            ),
            (
                MICROSOFT_ROOT,
                "5367f20c7ade0e2bca790915056d086b720c33c1fa2a2661acf787e3292e1270",
            ),
        ] {
            let digest: String = Sha256::digest(root)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(digest, fingerprint);
            let root = Certificate::parse(root).unwrap();
            root.check_issued_by(&root).unwrap();
        }
    }

    #[test]
    fn a_timestamp_is_dated_near_this_computer_s_clock() {
        let now = seconds(SystemTime::now());
        let at = |seconds: i64| Stamp {
            time: generalized(seconds),
            ..Stamp::default()
        };
        stamped(&at(now - 3600)).unwrap();
        stamped(&at(now + 3600)).unwrap();
        refused(&at(now - 2 * 86_400), "more than a day");
        refused(&at(now + 2 * 86_400), "more than a day");
        refused(&at(0), "more than a day");
        refused(
            &Stamp {
                time: "20261317120000Z".to_owned(),
                ..Stamp::default()
            },
            "not a valid time",
        );
    }

    #[test]
    fn reads_generalized_times() {
        assert_eq!(generalized_time("19700101000000Z"), Some(0));
        assert_eq!(generalized_time("20261217120000Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20261217120000.123Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20240229235960Z"), Some(1_709_251_200));
        assert_eq!(generalized_time("20000229000000Z"), Some(951_782_400));
        assert_eq!(generalized_time("20261231000000Z"), Some(1_798_675_200));
        for wrong in [
            "",
            "20261217120000",
            "20261217120000+0100",
            "2026121712000Z",
            "20261217120000.Z",
            "20261317120000Z",
            "20261200120000Z",
            "20261217240000Z",
            "2026121712x000Z",
            // Days the month doesn't have.
            "20261131120000Z",
            "20260431120000Z",
            "20260230120000Z",
            "20260229120000Z",
            "19000229120000Z",
            "20261232120000Z",
        ] {
            assert_eq!(generalized_time(wrong), None, "{wrong}");
        }
        for seconds in [0, 1_797_508_800, 951_782_400, -86_400, 4_102_444_799] {
            assert_eq!(
                generalized_time(&generalized(seconds)),
                Some(seconds),
                "{seconds}"
            );
        }
    }
}
