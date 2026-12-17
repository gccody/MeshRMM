//! Authenticode signatures of MeshRMM's Windows builds.
//!
//! Releases ship the Windows Agent and viewer unsigned. A company's server
//! signs them with its own code signing certificate (see the server's
//! `downloads::authenticode`), and this crate does what that needs in
//! process, with no Windows SDK: the PE image's Authenticode digest
//! ([`image_digest`]), the signature around a value any key makes
//! ([`ToBeSigned`]), its RFC 3161 timestamp ([`timestamp`]), and the
//! signed file ([`embed`]). It also checks a signature ([`verify`]), as the
//! Agent checks its own and its updates'.
//!
//! A MeshRMM server's signature carries two attributes of its own:
//!
//! - the server's origin, authenticated, so a company-signed Agent works
//!   only with the server that signed it and can't be pointed at another;
//! - for the Agent, an empty enrollment slot, unauthenticated, so the
//!   website can write a device's enrollment into the signed build without
//!   invalidating its signature (see [`enrollment`]).
//!
//! The release key signs each Windows build's Authenticode digest rather
//! than its SHA-256, and signing doesn't change that digest, so the release
//! signature covers a company's signed build as well as the release's.
mod cms;
mod der;
pub mod enrollment;
mod oid;
mod pe;
mod sign;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod time;
pub mod timestamp;
mod x509;

use std::io::{Read, Seek};
use std::ops::Range;

pub use pe::{Layout, embed, image_digest, image_digest_of};
pub use sign::{Statement, ToBeSigned};

/// A certificate table larger than this isn't a MeshRMM build's.
pub const SIGNATURE_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the file is not a Windows executable")]
    NotPe,
    #[error("the file or its signature is malformed: {0}")]
    Malformed(&'static str),
    #[error("the signature uses {0}, which MeshRMM does not support")]
    Unsupported(&'static str),
    #[error("the signature is not valid: {0}")]
    BadSignature(&'static str),
    #[error("the file is already signed")]
    AlreadySigned,
    #[error("the file or its signature is too large")]
    TooLarge,
    #[error("{0}")]
    Timestamp(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A PE file's Authenticode signature, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// The Authenticode digest of the file, which the signature covers.
    pub image_digest: [u8; 32],
    pub signer: Signer,
    /// Where in the file the enrollment slot is, if it has one.
    pub enrollment_slot: Option<Range<u64>>,
}

/// Who signed a PE file, as its signature says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    /// The origin of the MeshRMM server that signed the file, if a MeshRMM
    /// server signed it.
    pub origin: Option<String>,
    /// The signer's name, from its certificate.
    pub name: String,
    /// The subject of the signer's certificate, as it encodes the Name:
    /// whom the certificate authority vouches for.
    pub subject: Vec<u8>,
}

impl Signer {
    fn new(origin: Option<&str>, certificate: &x509::Certificate<'_>) -> Self {
        Self {
            origin: origin.map(str::to_owned),
            name: certificate.subject_name(),
            subject: certificate.subject.to_vec(),
        }
    }
}

/// Checks the Authenticode signature of the PE file `file`: that it covers
/// the file as it is, and that its signer's certificate's key made it.
/// `None` means the file isn't signed. Whether the signer is trusted is for
/// Windows to decide (`WinVerifyTrust`).
pub fn verify(file: &[u8]) -> Result<Option<Signature>, Error> {
    let layout = Layout::parse(file, file.len() as u64)?;
    let Some(range) = layout.certificate_table else {
        return Ok(None);
    };
    let table = &file[range.start as usize..];
    if table.len() as u64 > SIGNATURE_LIMIT {
        return Err(Error::Malformed(
            "the PE file's certificate table is too large",
        ));
    }
    checked(table, range.start, image_digest(file)?).map(Some)
}

/// [`verify`] for the file `reader` reads, which it reads a piece at a time.
pub fn verify_file(reader: &mut (impl Read + Seek)) -> Result<Option<Signature>, Error> {
    let (layout, table) = pe::read_layout(reader)?;
    let Some(range) = layout.certificate_table else {
        return Ok(None);
    };
    checked(&table, range.start, image_digest_of(reader)?).map(Some)
}

/// Who signed the PE file `reader` reads, as its signature says, or `None`
/// when it isn't signed. Unlike [`verify_file`] it reads only the headers
/// and the signature, not the whole file, and doesn't check that the
/// signature covers the file or that the signer made it: it's for a program
/// asking who it is, which only an administrator can change, and whose
/// signature, when a policy asks, Windows checks before running it.
pub fn read_signer(reader: &mut (impl Read + Seek)) -> Result<Option<Signer>, Error> {
    let (layout, table) = pe::read_layout(reader)?;
    if layout.certificate_table.is_none() {
        return Ok(None);
    }
    let (signed_data, offset) = pe::signed_data(&table)?;
    let parsed = cms::Authenticode::parse(signed_data, offset)?;
    let certificate = parsed.signer_certificate()?;
    Ok(Some(Signer::new(parsed.origin, &certificate)))
}

/// Checks the signature in the certificate table `table`, which starts at
/// `table_offset` in a file whose Authenticode digest is `digest`.
fn checked(table: &[u8], table_offset: u64, digest: [u8; 32]) -> Result<Signature, Error> {
    let (signed_data, offset) = pe::signed_data(table)?;
    let parsed = cms::Authenticode::parse(signed_data, offset)?;
    if parsed.image_digest != digest {
        return Err(Error::BadSignature(
            "the file was changed after it was signed",
        ));
    }
    let certificate = parsed.verify_signer()?;
    Ok(Signature {
        image_digest: digest,
        signer: Signer::new(parsed.origin, &certificate),
        enrollment_slot: parsed
            .enrollment_slot
            .map(|slot| table_offset + slot.start as u64..table_offset + slot.end as u64),
    })
}

/// Hexadecimal, as release signatures and manifests write digests.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, TestSigner};

    const ORIGIN: &str = "https://rmm.example.com";

    fn statement(slot: bool) -> Statement<'static> {
        Statement {
            origin: Some(ORIGIN),
            program_name: Some("MeshRMM Agent"),
            enrollment_slot: slot,
        }
    }

    #[test]
    fn a_signed_file_verifies_and_names_its_origin_and_slot() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        assert_eq!(verify(&unsigned).unwrap(), None);
        let signed = signer.sign(&unsigned, &statement(true));
        let signature = verify(&signed).unwrap().unwrap();
        assert_eq!(signature.image_digest, image_digest(&unsigned).unwrap());
        assert_eq!(signature.signer.origin.as_deref(), Some(ORIGIN));
        assert_eq!(signature.signer.name, "Contoso Ltd");
        let leaf = x509::Certificate::parse(&signer.certificates()[0]).unwrap();
        assert_eq!(signature.signer.subject, leaf.subject);
        let slot = signature.enrollment_slot.clone().unwrap();
        assert_eq!(slot.end - slot.start, enrollment::SLOT_BYTES as u64);
        let slot = slot.start as usize..slot.end as usize;
        assert_eq!(
            signed[slot.start - enrollment::SLOT_HEADER.len()..slot.start],
            enrollment::SLOT_HEADER
        );
        assert_eq!(enrollment::read(&signed[slot]).unwrap(), None);
        assert_eq!(
            verify_file(&mut std::io::Cursor::new(&signed)).unwrap(),
            Some(signature)
        );

        // The viewer's signature has no slot.
        let viewer = signer.sign(&unsigned, &statement(false));
        assert_eq!(verify(&viewer).unwrap().unwrap().enrollment_slot, None);
    }

    #[test]
    fn writing_the_slot_keeps_the_signature_and_the_image_digest() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let signed = signer.sign(&unsigned, &statement(true));
        let slot = verify(&signed).unwrap().unwrap().enrollment_slot.unwrap();
        let slot = slot.start as usize..slot.end as usize;
        let mut enrolled = signed.clone();
        enrollment::write(&mut enrolled[slot.clone()], br#"{"server":"x"}"#).unwrap();
        let signature = verify(&enrolled).unwrap().unwrap();
        assert_eq!(signature.signer.origin.as_deref(), Some(ORIGIN));
        assert_eq!(
            enrollment::read(&enrolled[slot.clone()]).unwrap(),
            Some(&br#"{"server":"x"}"#[..])
        );
        assert_eq!(
            image_digest(&enrolled).unwrap(),
            image_digest(&unsigned).unwrap()
        );
        // Emptying it gives back the build the server signed.
        enrolled[slot].fill(0);
        assert_eq!(enrolled, signed);
    }

    #[test]
    fn a_changed_file_or_signature_fails() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let signed = signer.sign(&unsigned, &statement(true));

        let mut code = signed.clone();
        code[0x200] ^= 1;
        assert!(matches!(verify(&code), Err(Error::BadSignature(_))));

        // Re-pointing the build at another server changes a signed
        // attribute, which the signature covers.
        let at = |bytes: &[u8], needle: &[u8]| {
            bytes
                .windows(needle.len())
                .position(|window| window == needle)
                .unwrap()
        };
        let mut repointed = signed.clone();
        let origin = at(&repointed, ORIGIN.as_bytes());
        repointed[origin..origin + ORIGIN.len()].copy_from_slice(b"https://rmm.evilxxx.com");
        assert!(matches!(verify(&repointed), Err(Error::BadSignature(_))));

        // Another build's signature.
        let other = signer.sign(&testing::pe(b"other code"), &statement(true));
        let layout = Layout::parse(&other, other.len() as u64).unwrap();
        let table = layout.certificate_table.unwrap().start as usize;
        let (signed_data, _) = pe::signed_data(&other[table..]).unwrap();
        let swapped = embed(&unsigned, signed_data).unwrap();
        assert!(matches!(verify(&swapped), Err(Error::BadSignature(_))));

        // Data after the signature.
        let mut appended = signed.clone();
        appended.extend_from_slice(b"MESHRMM-BOOTSTRAP-V1");
        assert!(verify(&appended).is_err());
    }

    #[test]
    fn a_signature_by_another_key_than_the_certificate_s_fails() {
        let signer = TestSigner::new("Contoso Ltd");
        let impostor = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(true));
        let signature = impostor.signature(to_be_signed.message());
        assert!(matches!(
            to_be_signed.finish(signer.certificates(), &signature, None),
            Err(Error::BadSignature(_))
        ));
    }

    #[test]
    fn the_signer_is_found_in_a_chain_in_any_order() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(true));
        let signature = signer.signature(to_be_signed.message());
        let mut chain = signer.certificates().to_vec();
        chain.reverse();
        let signed = embed(
            &unsigned,
            &to_be_signed.finish(&chain, &signature, None).unwrap(),
        )
        .unwrap();
        assert_eq!(verify(&signed).unwrap().unwrap().signer.name, "Contoso Ltd");
        // Without the signer's certificate there is no signer.
        assert!(matches!(
            to_be_signed.finish(&chain[..1], &signature, None),
            Err(Error::BadSignature(_))
        ));
    }

    #[test]
    fn only_a_code_signing_certificate_signs() {
        let signer = TestSigner::without_code_signing("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(true));
        let signature = signer.signature(to_be_signed.message());
        assert!(matches!(
            to_be_signed.finish(signer.certificates(), &signature, None),
            Err(Error::BadSignature(_))
        ));

        // One that names no extended key usage may sign anything.
        let signer = TestSigner::without_extended_key_usage("Contoso Ltd");
        let signed = signer.sign(&unsigned, &statement(true));
        assert_eq!(verify(&signed).unwrap().unwrap().signer.name, "Contoso Ltd");
    }

    #[test]
    fn the_signature_covers_the_image_digest_it_claims() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let signed = signer.sign(&unsigned, &statement(true));
        let table = Layout::parse(&signed, signed.len() as u64)
            .unwrap()
            .certificate_table
            .unwrap()
            .start as usize;
        let (signed_data, _) = pe::signed_data(&signed[table..]).unwrap();

        // Changing the code and writing the changed code's digest into the
        // signed content leaves a signature whose messageDigest attribute,
        // which the signer signed, is of the content as it was.
        let mut changed = unsigned.clone();
        changed[0x200] ^= 1;
        let old = image_digest(&unsigned).unwrap();
        let new = image_digest(&changed).unwrap();
        let at = signed_data
            .windows(old.len())
            .position(|window| window == old)
            .unwrap();
        let mut rewritten = signed_data.to_vec();
        rewritten[at..at + 32].copy_from_slice(&new);
        let error = verify(&embed(&changed, &rewritten).unwrap()).unwrap_err();
        assert!(
            matches!(
                error,
                Error::BadSignature("the signed attributes do not match the signed content")
            ),
            "{error}"
        );
    }

    #[test]
    fn the_signed_attributes_must_name_the_signed_content() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let digest = image_digest(&unsigned).unwrap();
        // Signed by the right key, but calling what it signs plain data.
        let to_be_signed = ToBeSigned::naming(&digest, &statement(false), oid::DATA);
        let signature = signer.signature(to_be_signed.message());
        let leaf = x509::Certificate::parse(&signer.certificates()[0]).unwrap();
        let signed_data = to_be_signed.assemble(&leaf, signer.certificates(), &signature, None);
        let error = verify(&embed(&unsigned, &signed_data).unwrap()).unwrap_err();
        assert!(
            matches!(
                error,
                Error::BadSignature("the signed attributes name another content type")
            ),
            "{error}"
        );
        assert!(
            to_be_signed
                .finish(signer.certificates(), &signature, None)
                .is_err()
        );
    }

    #[test]
    fn the_signer_is_the_certificate_the_signer_info_names() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(false));
        let signature = signer.signature(to_be_signed.message());

        // Naming the CA, whose key didn't sign, though the leaf's did.
        let ca = x509::Certificate::parse(&signer.ca).unwrap();
        let signed_data = to_be_signed.assemble(&ca, signer.certificates(), &signature, None);
        let error = verify(&embed(&unsigned, &signed_data).unwrap()).unwrap_err();
        assert!(
            matches!(
                error,
                Error::BadSignature("the signer's signature does not verify")
            ),
            "{error}"
        );

        // Another certificate with the signer's issuer and serial number,
        // which could be anyone's: which one signed is ambiguous.
        let leaf = x509::Certificate::parse(&signer.certificates()[0]).unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.distinguished_name = rcgen::DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "MeshRMM test CA");
        let issuer = rcgen::Issuer::new(ca_params, rcgen::KeyPair::generate().unwrap());
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Fabrikam");
        params.serial_number = Some(rcgen::SerialNumber::from_slice(leaf.serial));
        let impostor = params
            .signed_by(&rcgen::KeyPair::generate().unwrap(), &issuer)
            .unwrap()
            .der()
            .to_vec();
        let parsed = x509::Certificate::parse(&impostor).unwrap();
        assert_eq!((parsed.issuer, parsed.serial), (leaf.issuer, leaf.serial));
        let mut chain = signer.certificates().to_vec();
        chain.push(impostor);
        let signed_data = to_be_signed.assemble(&leaf, &chain, &signature, None);
        let error = verify(&embed(&unsigned, &signed_data).unwrap()).unwrap_err();
        assert!(
            matches!(
                error,
                Error::Malformed("two certificates have the signer's issuer and serial number")
            ),
            "{error}"
        );
        // The same certificate twice is still one.
        let mut chain = signer.certificates().to_vec();
        chain.push(signer.certificates()[0].clone());
        let signed_data = to_be_signed.assemble(&leaf, &chain, &signature, None);
        verify(&embed(&unsigned, &signed_data).unwrap())
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_chain_may_hold_certificates_this_crate_cannot_read() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(true));
        let signature = signer.signature(to_be_signed.message());

        // An Ed25519 root, and a certificate whose serial number has a
        // redundant leading zero, as some authorities issued them.
        let ed25519 = rcgen::CertificateParams::new(Vec::<String>::new())
            .unwrap()
            .self_signed(&rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap())
            .unwrap()
            .der()
            .to_vec();
        let leaf = x509::Certificate::parse(&signer.certificates()[0]).unwrap();
        let mut serial = leaf.serial.to_vec();
        *serial.last_mut().unwrap() ^= 1;
        let padded = reissued(
            &signer.certificates()[0],
            &[&[0, 0][..], &serial].concat(),
            None,
        );
        let mut chain = signer.certificates().to_vec();
        chain.extend([ed25519.clone(), padded.clone()]);
        let signed = embed(
            &unsigned,
            &to_be_signed.finish(&chain, &signature, None).unwrap(),
        )
        .unwrap();
        assert_eq!(verify(&signed).unwrap().unwrap().signer.name, "Contoso Ltd");
        for certificate in [&ed25519, &padded] {
            assert!(
                signed
                    .windows(certificate.len())
                    .any(|window| window == &certificate[..])
            );
        }
        // But not what isn't a certificate at all.
        chain.push(b"not DER".to_vec());
        assert!(matches!(
            to_be_signed.finish(&chain, &signature, None),
            Err(Error::Malformed(_))
        ));
    }

    /// `certificate` with the serial number whose INTEGER contents are
    /// `serial` and, if given, the encoded Name `subject`, its signature
    /// left empty.
    fn reissued(certificate: &[u8], serial: &[u8], subject: Option<&[u8]>) -> Vec<u8> {
        let mut outer = der::single(certificate).unwrap().contents();
        let mut tbs = outer.expect(der::SEQUENCE).unwrap().contents();
        let version = tbs.expect(der::context(0)).unwrap().raw;
        tbs.expect(der::INTEGER).unwrap();
        let algorithm = tbs.expect(der::SEQUENCE).unwrap().raw;
        let issuer = tbs.expect(der::SEQUENCE).unwrap().raw;
        let validity = tbs.expect(der::SEQUENCE).unwrap().raw;
        let named = tbs.expect(der::SEQUENCE).unwrap().raw;
        let mut rest = Vec::new();
        while !tbs.is_empty() {
            rest.extend_from_slice(tbs.read().unwrap().raw);
        }
        der::sequence(&[
            &der::sequence(&[
                version,
                &der::tlv(der::INTEGER, serial),
                algorithm,
                issuer,
                validity,
                subject.unwrap_or(named),
                &rest,
            ]),
            &der::algorithm_without_parameters(oid::ECDSA_WITH_SHA256),
            &[der::BIT_STRING, 1, 0],
        ])
    }

    #[test]
    fn serial_numbers_are_compared_as_numbers() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let to_be_signed = ToBeSigned::new(&image_digest(&unsigned).unwrap(), &statement(false));
        let signature = signer.signature(to_be_signed.message());
        let real = signer.certificates()[0].clone();
        let leaf = x509::Certificate::parse(&real).unwrap();

        // A certificate for the signer's key, with its issuer and its serial
        // number written with a redundant leading byte, that names someone
        // else. Windows compares serial numbers as numbers
        // (CertCompareIntegerBlob), so may take either for the signer's.
        let redundant = if leaf.serial[0] & 0x80 == 0 {
            0x00
        } else {
            0xff
        };
        let padded_serial = [&[redundant][..], leaf.serial].concat();
        let fabrikam = der::sequence(&[&der::tlv(
            der::SET,
            &der::sequence(&[
                &der::oid(oid::COMMON_NAME),
                &der::tlv(der::UTF8_STRING, b"Fabrikam"),
            ]),
        )]);
        let forged = reissued(&real, &padded_serial, Some(&fabrikam));
        let named_padded = x509::Certificate::parse(&forged).unwrap();
        assert_eq!(named_padded.issuer, leaf.issuer);
        assert_eq!(named_padded.subject_name(), "Fabrikam");
        let ca = signer.ca.clone();
        for (named, chain) in [
            (
                &named_padded,
                vec![forged.clone(), real.clone(), ca.clone()],
            ),
            (
                &named_padded,
                vec![real.clone(), forged.clone(), ca.clone()],
            ),
            (&leaf, vec![real.clone(), forged.clone(), ca.clone()]),
            (&leaf, vec![forged.clone(), real.clone(), ca.clone()]),
        ] {
            let signed = embed(
                &unsigned,
                &to_be_signed.assemble(named, &chain, &signature, None),
            )
            .unwrap();
            for error in [
                verify(&signed).unwrap_err(),
                read_signer(&mut std::io::Cursor::new(&signed)).unwrap_err(),
            ] {
                assert!(
                    matches!(
                        error,
                        Error::Malformed(
                            "two certificates have the signer's issuer and serial number"
                        )
                    ),
                    "{error}"
                );
            }
        }

        // A SignerInfo that writes the signer's serial number with a
        // redundant byte still names its certificate, as Windows reads it.
        let signed = embed(
            &unsigned,
            &to_be_signed.assemble(&named_padded, &[real.clone(), ca], &signature, None),
        )
        .unwrap();
        assert_eq!(verify(&signed).unwrap().unwrap().signer.name, "Contoso Ltd");
    }

    #[test]
    fn reads_who_signed_without_reading_the_whole_file() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        assert_eq!(
            read_signer(&mut std::io::Cursor::new(&unsigned)).unwrap(),
            None
        );
        let signed = signer.sign(&unsigned, &statement(true));
        let expected = verify(&signed).unwrap().unwrap().signer;
        assert_eq!(
            read_signer(&mut std::io::Cursor::new(&signed)).unwrap(),
            Some(expected.clone())
        );
        // It doesn't hash the image, so a changed one reads the same; the
        // file's signature is for Windows to check.
        let mut changed = signed.clone();
        changed[0x200] ^= 1;
        assert!(verify(&changed).is_err());
        assert_eq!(
            read_signer(&mut std::io::Cursor::new(&changed)).unwrap(),
            Some(expected)
        );
        // A signature it can't read is an error, not a missing signature:
        // here one with a SHA-384 image digest. The first SHA-256 in the
        // signature is SignedData's digest algorithm, the next the image
        // digest's.
        let find = |bytes: &[u8], from: usize| {
            bytes[from..]
                .windows(oid::SHA256.len())
                .position(|window| window == oid::SHA256)
                .unwrap()
                + from
        };
        let table = Layout::parse(&signed, signed.len() as u64)
            .unwrap()
            .certificate_table
            .unwrap()
            .start as usize;
        let image = find(&signed, find(&signed, table) + 1);
        let mut sha384 = signed.clone();
        sha384[image + oid::SHA256.len() - 1] = 0x02;
        assert!(matches!(
            read_signer(&mut std::io::Cursor::new(&sha384)),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn the_signature_has_the_structure_windows_expects() {
        let signer = TestSigner::new("Contoso Ltd");
        let unsigned = testing::pe(b"agent code");
        let digest = image_digest(&unsigned).unwrap();
        let to_be_signed = ToBeSigned::new(&digest, &statement(true));
        let signature = signer.signature(to_be_signed.message());
        let timestamp = timestamp::token(
            &testing::timestamp_response(&timestamp::request(&signature, 7)),
            &signature,
            7,
            std::time::SystemTime::now(),
            &[testing::timestamp_root()],
        )
        .unwrap();
        let signed_data = to_be_signed
            .finish(signer.certificates(), &signature, Some(&timestamp.der))
            .unwrap();

        // ContentInfo { signedData, [0] SignedData }
        let mut content_info = der::single(&signed_data).unwrap().contents();
        assert_eq!(
            content_info.expect(der::OID).unwrap().value,
            oid::SIGNED_DATA
        );
        let mut signed = content_info
            .expect(der::context(0))
            .unwrap()
            .contents()
            .expect(der::SEQUENCE)
            .unwrap()
            .contents();
        assert_eq!(signed.small_integer().unwrap(), 1);
        let mut algorithms = signed.expect(der::SET).unwrap().contents();
        assert_eq!(algorithms.algorithm().unwrap(), oid::SHA256);
        let mut content = signed.expect(der::SEQUENCE).unwrap().contents();
        assert_eq!(
            content.expect(der::OID).unwrap().value,
            oid::SPC_INDIRECT_DATA
        );
        let indirect = content
            .expect(der::context(0))
            .unwrap()
            .contents()
            .expect(der::SEQUENCE)
            .unwrap();
        // The image data, then the image's SHA-256 digest.
        let mut fields = indirect.contents();
        let mut data = fields.expect(der::SEQUENCE).unwrap().contents();
        assert_eq!(data.expect(der::OID).unwrap().value, oid::SPC_PE_IMAGE_DATA);
        let mut digest_info = fields.expect(der::SEQUENCE).unwrap().contents();
        assert_eq!(digest_info.algorithm().unwrap(), oid::SHA256);
        assert_eq!(digest_info.expect(der::OCTET_STRING).unwrap().value, digest);
        // Every certificate of the chain.
        let mut certificates = signed.expect(der::context(0)).unwrap().contents();
        let mut count = 0;
        while !certificates.is_empty() {
            certificates.expect(der::SEQUENCE).unwrap();
            count += 1;
        }
        assert_eq!(count, signer.certificates().len());
        let mut signer_infos = signed.expect(der::SET).unwrap().contents();
        signed.finish().unwrap();
        let mut signer_info = signer_infos.expect(der::SEQUENCE).unwrap().contents();
        signer_infos.finish().unwrap();
        assert_eq!(signer_info.small_integer().unwrap(), 1);
        signer_info.expect(der::SEQUENCE).unwrap();
        assert_eq!(signer_info.algorithm().unwrap(), oid::SHA256);
        // The authenticated attributes: content type, message digest, the
        // statement type, the program name and the origin.
        let mut attributes = signer_info.expect(der::context(0)).unwrap().contents();
        let mut kinds = Vec::new();
        while !attributes.is_empty() {
            let mut attribute = attributes.expect(der::SEQUENCE).unwrap().contents();
            kinds.push(attribute.expect(der::OID).unwrap().value.to_vec());
        }
        kinds.sort();
        let mut expected = vec![
            oid::CONTENT_TYPE.to_vec(),
            oid::MESSAGE_DIGEST.to_vec(),
            oid::SPC_STATEMENT_TYPE.to_vec(),
            oid::SPC_SP_OPUS_INFO.to_vec(),
            oid::MESHRMM_ORIGIN.to_vec(),
        ];
        expected.sort();
        assert_eq!(kinds, expected);
        assert_eq!(signer_info.algorithm().unwrap(), oid::ECDSA_WITH_SHA256);
        assert_eq!(
            signer_info.expect(der::OCTET_STRING).unwrap().value,
            signature
        );
        // The timestamp and the slot.
        let mut unauthenticated = signer_info.expect(der::context(1)).unwrap().contents();
        signer_info.finish().unwrap();
        let mut kinds = Vec::new();
        while !unauthenticated.is_empty() {
            let mut attribute = unauthenticated.expect(der::SEQUENCE).unwrap().contents();
            let kind = attribute.expect(der::OID).unwrap().value.to_vec();
            let value = attribute.expect(der::SET).unwrap();
            if kind == oid::RFC3161_TIMESTAMP {
                assert_eq!(value.value, timestamp.der);
            }
            kinds.push(kind);
        }
        kinds.sort();
        let mut expected = vec![
            oid::MESHRMM_ENROLLMENT.to_vec(),
            oid::RFC3161_TIMESTAMP.to_vec(),
        ];
        expected.sort();
        assert_eq!(kinds, expected);

        let file = embed(&unsigned, &signed_data).unwrap();
        assert!(verify(&file).unwrap().is_some());
    }
}
