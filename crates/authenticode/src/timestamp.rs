//! RFC 3161 timestamps of a signature, which keep it valid after its
//! certificate expires. Authenticode timestamps the signature value: the
//! request's message imprint is its SHA-256 digest.
//!
//! The server sends [`request`] to a timestamp authority (as
//! `application/timestamp-query`) and passes the answer to [`token`], which
//! checks that the authority signed it, and that the authority's
//! certificate chains to one of the roots the server trusts for timestamps,
//! such as [`DIGICERT_ROOT`] and [`MICROSOFT_ROOT`], through certificates
//! valid when the authority dated it. A token from anyone else, such as one
//! between the server and the authority, would be kept in every signed
//! build, and Windows would refuse them all. Windows still checks the chain
//! as it does, with its revocation.
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::cms::{Hash, SignedData, SignerInfo};
use crate::der::{self, Reader};
use crate::time::{generalized_time, readable, seconds};
use crate::x509::{self, Certificate};
use crate::{Error, oid};

/// DigiCert Trusted Root G4, DER, the root of DigiCert's time-stamping
/// service (`http://timestamp.digicert.com`), which Windows trusts. SHA-256
/// fingerprint 552F7BDCF1A7AF9E6CE672017F4F12ABF77240C78E761AC203D1D9D20AC89988.
pub const DIGICERT_ROOT: &[u8] = include_bytes!("timestamp/digicert-trusted-root-g4.der");
/// Microsoft Identity Verification Root Certificate Authority 2020, DER, the
/// root of Azure Trusted Signing's time-stamping service
/// (`https://timestamp.acs.microsoft.com`), which Windows trusts. SHA-256
/// fingerprint 5367F20C7ADE0E2BCA790915056D086B720C33C1FA2A2661ACF787E3292E1270.
pub const MICROSOFT_ROOT: &[u8] =
    include_bytes!("timestamp/microsoft-identity-verification-root-2020.der");
/// How many certificate authorities a timestamp's chain may have between its
/// authority's certificate and the root.
const MAX_INTERMEDIATES: usize = 4;
/// How many certificates a token may carry. A time-stamping service sends
/// its own and those of the certificate authorities above it, two or three:
/// DigiCert's tokens carry three, Microsoft's two. More would only make the
/// chain slower to check.
pub const MAX_CERTIFICATES: usize = 8;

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
/// for time stamping, all of them valid when the token is dated. The token
/// may carry at most [`MAX_CERTIFICATES`].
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

/// Reads the DER certificate `root` as [`token`] reads the roots it's given,
/// and returns its name. One it can't read makes every timestamp fail, so
/// whoever trusts a root for timestamps should check it with this first.
pub fn read_root(root: &[u8]) -> Result<String, Error> {
    Certificate::parse(root)
        .map(|root| root.subject_name())
        .map_err(|error| {
            Error::Timestamp(format!(
                "MeshRMM can't read it as a DER certificate: {}",
                reason(&error)
            ))
        })
}

/// What went wrong, without the words about files and signatures the
/// errors of a signature check start with.
fn reason(error: &Error) -> String {
    match error {
        Error::Malformed(reason) | Error::BadSignature(reason) => (*reason).to_owned(),
        Error::Unsupported(what) => format!("it uses {what}, which MeshRMM does not support"),
        other => other.to_string(),
    }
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
        .enumerate()
        .map(|(index, root)| {
            Certificate::parse(root).map_err(|error| {
                Error::Timestamp(format!(
                    "root certificate {} of the {} trusted for timestamps can't be read: {}",
                    index + 1,
                    roots.len(),
                    reason(&error)
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let signed_data = SignedData::parse(token, 0)?;
    if signed_data.certificates.len() > MAX_CERTIFICATES {
        return Err(Error::Timestamp(format!(
            "the timestamp carries {} certificates; a time-stamping service sends its own and its certificate authorities', and MeshRMM reads at most {MAX_CERTIFICATES}",
            signed_data.certificates.len()
        )));
    }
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
    let (time, stamped) = read_tst_info(tst_info, signature, nonce)?;
    let now = seconds(now);
    if stamped.abs_diff(now) > MAX_CLOCK_DIFFERENCE.as_secs() {
        return Err(Error::Timestamp(format!(
            "the timestamp's time, {}, is more than a day from this computer's clock, {}; check the clock, or the time-stamping service",
            readable(stamped),
            readable(now)
        )));
    }
    let root = chain_root(&authority, &signed_data.certificates, &roots, stamped)?;
    Ok(Token {
        der: token.to_vec(),
        time,
        authority: authority.subject_name(),
        root: root.subject_name(),
    })
}

/// The time the TSTInfo `tst_info` stamps, as it's written and in seconds
/// since the Unix epoch, once it's checked to be a timestamp of `signature`
/// answering the request with `nonce`.
fn read_tst_info(tst_info: &[u8], signature: &[u8], nonce: u64) -> Result<(String, i64), Error> {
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
    Ok((time, stamped))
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

/// The root among `roots` that vouches for the timestamp authority's
/// certificate `authority` through `certificates`, the token's: certificate
/// authorities, each issuing the next and allowed to issue certificates for
/// time stamping, at most [`MAX_INTERMEDIATES`] of them between the root and
/// the authority, and no more below any than it allows. Every certificate in
/// the chain, the root's included, must be valid at `stamped`, when the
/// authority dated the token.
///
/// The search goes breadth first, from the authority's certificate up, so
/// the first root it finds is the nearest, and it looks for each
/// certificate's issuers once. However the token's certificates issue one
/// another, it checks at most a signature for each pair of them, and one for
/// each of them and each root.
fn chain_root<'a, 'r>(
    authority: &Certificate<'a>,
    certificates: &[&'a [u8]],
    roots: &'r [Certificate<'r>],
    stamped: i64,
) -> Result<&'r Certificate<'r>, Error> {
    let refused = |reason: String| {
        Error::Timestamp(format!(
            "the timestamp's authority, {}, {reason}",
            authority.subject_name()
        ))
    };
    if !authority.valid_at(stamped) {
        return Err(refused(format!(
            "has a certificate {}, and the timestamp is dated {}",
            authority.dates(),
            readable(stamped)
        )));
    }
    let roots = roots.iter().filter(|root| root.may_stamp_time());
    // Trusted itself.
    if let Some(root) = roots.clone().find(|root| root.raw == authority.raw) {
        return Ok(root);
    }
    // A certificate this crate can't read can't be checked, so it can't be in the chain.
    let mut authorities: Vec<Certificate<'a>> = Vec::new();
    for raw in certificates {
        if let Ok(certificate) = Certificate::parse(raw)
            && certificate.may_stamp_time()
            && !authorities.iter().any(|known| known.raw == certificate.raw)
        {
            authorities.push(certificate);
        }
    }
    let mut seen: Vec<bool> = authorities
        .iter()
        .map(|known| known.raw == authority.raw)
        .collect();
    // Why the first certificate that issued one in the chain can't vouch for it, if one can't.
    let mut unusable = None;
    let mut level = vec![authority];
    // The level's certificates are `depth` above the authority's; a certificate isn't seen twice,
    // so a chain can't be longer than the token's certificates.
    for depth in 0..=authorities.len() {
        // A root that issued one of them ends a chain with `depth` certificate authorities.
        for certificate in &level {
            for root in roots.clone() {
                if certificate.check_issued_by(root).is_err() {
                    continue;
                }
                if depth > MAX_INTERMEDIATES {
                    return Err(refused(format!(
                        "is vouched for by the root {} only through {depth} certificate authorities, and MeshRMM accepts at most {MAX_INTERMEDIATES}",
                        root.subject_name()
                    )));
                }
                match why_unusable(root, depth, stamped) {
                    Some(reason) => {
                        unusable.get_or_insert(reason);
                    }
                    None => return Ok(root),
                }
            }
        }
        // The certificate authorities that issued them, which have `depth` below them.
        let mut next = Vec::new();
        for certificate in &level {
            for (issuer, seen) in authorities.iter().zip(&mut seen) {
                if *seen || certificate.check_issued_by(issuer).is_err() {
                    continue;
                }
                *seen = true;
                match why_unusable(issuer, depth, stamped) {
                    Some(reason) => {
                        unusable.get_or_insert(reason);
                    }
                    None => next.push(issuer),
                }
            }
        }
        if next.is_empty() {
            break;
        }
        level = next;
    }
    let leads_to = unusable.unwrap_or_else(|| {
        format!(
            "{}, and no trusted root by that name signed it",
            x509::name(level[0].issuer).unwrap_or_else(|| "an unnamed issuer".to_owned())
        )
    });
    Err(refused(format!(
        "isn't vouched for by a root trusted for timestamps: its certificate chain leads to {leads_to}"
    )))
}

/// Why `issuer`, which issued a certificate in a timestamp's chain with
/// `below` certificate authorities between it and the timestamp authority's
/// certificate, can't vouch for the chain of a timestamp dated `stamped`, if
/// it can't: it isn't valid then, or allows fewer below it.
fn why_unusable(issuer: &Certificate<'_>, below: usize, stamped: i64) -> Option<String> {
    if !issuer.valid_at(stamped) {
        return Some(format!(
            "{}, whose certificate is {}, and the timestamp is dated {}",
            issuer.subject_name(),
            issuer.dates(),
            readable(stamped)
        ));
    }
    match issuer.path_length {
        Some(limit) if below as u64 > limit => Some(format!(
            "{}, whose certificate allows at most {limit} certificate authorities below it, and the chain has {below}",
            issuer.subject_name()
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, Algorithm, Chain, Named, Stamp, Usage, Validity};
    use crate::time::generalized;
    use std::time::UNIX_EPOCH;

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

    fn chained(chain: Chain) -> Stamp {
        Stamp {
            chain,
            ..Stamp::default()
        }
    }

    /// What checking the token `stamp` describes says, and how many
    /// signatures that checked.
    fn stamped_counting(stamp: &Stamp) -> (Result<Token, Error>, usize) {
        let request = request(b"signature", 42);
        let response = testing::timestamp_response_with(&request, stamp);
        let roots = [testing::timestamp_root()];
        x509::SIGNATURE_CHECKS.with(|checks| checks.set(0));
        let checked = token(&response, b"signature", 42, SystemTime::now(), &roots);
        (checked, x509::SIGNATURE_CHECKS.with(std::cell::Cell::get))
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
    fn a_token_s_certificates_cost_a_signature_check_for_each_pair_at_most() {
        // Copies of a certificate authority, each issuing every other: a search that followed
        // every chain they make would check thousands of signatures, and with a few more copies,
        // millions.
        let copies = MAX_CERTIFICATES - 1;
        let (checked, checks) = stamped_counting(&chained(Chain::SameNameAuthorities(copies)));
        let error = checked.unwrap_err().to_string();
        assert!(
            error.contains("isn't vouched for by a root trusted for timestamps"),
            "{error}"
        );
        assert!(
            checks <= MAX_CERTIFICATES * MAX_CERTIFICATES,
            "{checks} signature checks"
        );
        // One more, and the token is refused before a signature is checked.
        let (checked, checks) = stamped_counting(&chained(Chain::SameNameAuthorities(copies + 1)));
        let error = checked.unwrap_err().to_string();
        assert!(
            error.contains(&format!("carries {} certificates", MAX_CERTIFICATES + 1)),
            "{error}"
        );
        assert_eq!(checks, 0);
    }

    #[test]
    fn a_chain_has_at_most_four_certificate_authorities() {
        let longest = stamped(&chained(Chain::Intermediates(MAX_INTERMEDIATES))).unwrap();
        assert_eq!(longest.root, "MeshRMM test timestamp root");
        refused(
            &chained(Chain::Intermediates(MAX_INTERMEDIATES + 1)),
            "is vouched for by the root MeshRMM test timestamp root only through 5 certificate authorities, and MeshRMM accepts at most 4",
        );
    }

    #[test]
    fn certificate_authorities_that_issued_each_other_end_the_search() {
        let (checked, checks) = stamped_counting(&chained(Chain::Cycle));
        let error = checked.unwrap_err().to_string();
        assert!(
            error.contains(
                "its certificate chain leads to MeshRMM test timestamp CA A, and no trusted root by that name signed it"
            ),
            "{error}"
        );
        // The token's signature, A's of the authority's certificate, and B's of A's.
        assert_eq!(checks, 3);
    }

    #[test]
    fn a_certificate_authority_allows_only_so_many_below_it() {
        refused(
            &chained(Chain::LimitedIntermediate),
            "its certificate chain leads to MeshRMM test timestamp CA 1, whose certificate allows at most 0 certificate authorities below it, and the chain has 1",
        );
    }

    #[test]
    fn every_certificate_in_the_chain_is_valid_when_the_timestamp_is_dated() {
        refused(
            &Stamp {
                validity: Validity::Expired,
                ..Stamp::default()
            },
            "MeshRMM test timestamps, has a certificate valid from 2001-01-01 00:00:00 UTC until 2001-12-31 00:00:00 UTC, and the timestamp is dated",
        );
        refused(
            &Stamp {
                validity: Validity::NotYet,
                ..Stamp::default()
            },
            "has a certificate valid from 2100-01-01 00:00:00 UTC until 2101-01-01 00:00:00 UTC",
        );
        refused(
            &chained(Chain::ExpiredIntermediate),
            "its certificate chain leads to MeshRMM test timestamp CA, whose certificate is valid from 2001-01-01 00:00:00 UTC until 2001-12-31 00:00:00 UTC, and the timestamp is dated",
        );
    }

    /// A root named "A root", made as `root` has it, a certificate
    /// authority it issued, and a time-stamping authority that one issued:
    /// their DER certificates.
    fn chain_under(root: impl FnOnce(&mut rcgen::CertificateParams)) -> [Vec<u8>; 3] {
        let authority = |name: &str| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.distinguished_name = rcgen::DistinguishedName::new();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, name);
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
            params
        };
        let mut root_params = authority("A root");
        root(&mut root_params);
        let root_key = rcgen::KeyPair::generate().unwrap();
        let ca_params = authority("A certificate authority");
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut leaf = authority("A timestamp authority");
        leaf.is_ca = rcgen::IsCa::ExplicitNoCa;
        [
            root_params.self_signed(&root_key).unwrap(),
            ca_params
                .signed_by(
                    &ca_key,
                    &rcgen::Issuer::from_params(&root_params, &root_key),
                )
                .unwrap(),
            leaf.signed_by(
                &rcgen::KeyPair::generate().unwrap(),
                &rcgen::Issuer::from_params(&ca_params, &ca_key),
            )
            .unwrap(),
        ]
        .map(|certificate| certificate.der().to_vec())
    }

    #[test]
    fn a_trusted_root_must_be_valid_and_allow_the_chain_below_it() {
        let check = |[root, ca, authority]: &[Vec<u8>; 3], stamped: i64| {
            let roots = [Certificate::parse(root).unwrap()];
            let authority = Certificate::parse(authority).unwrap();
            chain_root(&authority, &[ca.as_slice()], &roots, stamped)
                .map(|root| root.subject_name())
                .map_err(|error| error.to_string())
        };
        let now = seconds(SystemTime::now());
        // 2001-06-01.
        let in_2001 = 991_353_600;
        let expired = chain_under(|root| {
            root.not_before = rcgen::date_time_ymd(2001, 1, 1);
            root.not_after = rcgen::date_time_ymd(2001, 12, 31);
        });
        assert_eq!(check(&expired, in_2001).unwrap(), "A root");
        let error = check(&expired, now).unwrap_err();
        assert!(
            error.contains(
                "leads to A root, whose certificate is valid from 2001-01-01 00:00:00 UTC until 2001-12-31 00:00:00 UTC"
            ),
            "{error}"
        );
        let limited = chain_under(|root| {
            root.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        });
        let error = check(&limited, now).unwrap_err();
        assert!(
            error.contains(
                "leads to A root, whose certificate allows at most 0 certificate authorities below it, and the chain has 1"
            ),
            "{error}"
        );
        let allowing = chain_under(|root| {
            root.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(1));
        });
        assert_eq!(check(&allowing, now).unwrap(), "A root");
    }

    #[test]
    fn reads_a_root_as_a_token_s_check_does() {
        assert_eq!(
            read_root(DIGICERT_ROOT).unwrap(),
            "DigiCert Trusted Root G4"
        );
        // A length in a longer form than DER allows, as BER does.
        let root = MICROSOFT_ROOT;
        let mut ber = vec![root[0], 0x83, 0x00];
        ber.extend_from_slice(&root[2..]);
        for unreadable in [&b"not a certificate"[..], &ber] {
            let error = read_root(unreadable).unwrap_err().to_string();
            assert!(
                error.contains("MeshRMM can't read it as a DER certificate"),
                "{error}"
            );
        }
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
                chain_root(&authority, &[], &roots, seconds(SystemTime::now())).is_ok(),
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
}
