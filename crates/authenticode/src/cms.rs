//! Reading and checking the PKCS #7 SignedData of an Authenticode signature.
use std::ops::Range;

use sha2::{Digest, Sha256};

use crate::der::{self, Reader, Tlv};
use crate::x509::{self, Certificate};
use crate::{Error, enrollment, oid};

/// An Authenticode signature, parsed.
#[derive(Debug)]
pub(crate) struct Parsed<'a> {
    /// The image digest the signature claims.
    pub(crate) image_digest: &'a [u8],
    /// The SpcIndirectDataContent's contents octets, which the messageDigest
    /// attribute hashes.
    indirect_data: &'a [u8],
    /// The authenticated attributes' encoding, as `[0]`.
    authenticated: &'a [u8],
    message_digest: &'a [u8],
    pub(crate) origin: Option<&'a str>,
    signer_issuer: &'a [u8],
    signer_serial: &'a [u8],
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    certificates: Vec<&'a [u8]>,
    /// The enrollment slot's contents, by where they are in the input.
    pub(crate) enrollment_slot: Option<Range<usize>>,
}

impl<'a> Parsed<'a> {
    /// Parses the ContentInfo `input`, whose first byte is at `offset` in
    /// the file.
    pub(crate) fn parse(input: &'a [u8], offset: usize) -> Result<Self, Error> {
        let mut outer = Reader::new(input, offset);
        let mut content_info = outer.expect(der::SEQUENCE)?.contents();
        outer.finish()?;
        if content_info.expect(der::OID)?.value != oid::SIGNED_DATA {
            return Err(Error::Malformed("the signature is not PKCS #7 SignedData"));
        }
        let mut explicit = content_info.expect(der::context(0))?.contents();
        content_info.finish()?;
        let mut signed_data = explicit.expect(der::SEQUENCE)?.contents();
        explicit.finish()?;

        if signed_data.small_integer()? != 1 {
            return Err(Error::Unsupported("a SignedData version other than 1"));
        }
        let mut digest_algorithms = signed_data.expect(der::SET)?.contents();
        let mut sha256 = false;
        while !digest_algorithms.is_empty() {
            sha256 |= digest_algorithms.algorithm()? == oid::SHA256;
        }
        if !sha256 {
            return Err(Error::Unsupported("a signature not made with SHA-256"));
        }

        let mut content = signed_data.expect(der::SEQUENCE)?.contents();
        if content.expect(der::OID)?.value != oid::SPC_INDIRECT_DATA {
            return Err(Error::Malformed("the signature does not sign a PE image"));
        }
        let mut explicit = content.expect(der::context(0))?.contents();
        content.finish()?;
        let indirect = explicit.expect(der::SEQUENCE)?;
        explicit.finish()?;
        let image_digest = image_digest(indirect)?;

        let mut certificates = Vec::new();
        if let Some(set) = signed_data.optional(der::context(0))? {
            let mut set = set.contents();
            while !set.is_empty() {
                certificates.push(set.expect(der::SEQUENCE)?.raw);
            }
        }
        signed_data.optional(der::context(1))?; // CRLs
        let mut signer_infos = signed_data.expect(der::SET)?.contents();
        signed_data.finish()?;
        let signer_info = signer_infos.expect(der::SEQUENCE)?;
        if !signer_infos.is_empty() {
            return Err(Error::Unsupported("a signature with more than one signer"));
        }

        let mut signer = signer_info.contents();
        if signer.small_integer()? != 1 {
            return Err(Error::Unsupported("a SignerInfo version other than 1"));
        }
        let mut issuer_and_serial = signer.expect(der::SEQUENCE)?.contents();
        let signer_issuer = issuer_and_serial.expect(der::SEQUENCE)?.raw;
        let signer_serial = issuer_and_serial.expect(der::INTEGER)?.value;
        issuer_and_serial.finish()?;
        if signer.algorithm()? != oid::SHA256 {
            return Err(Error::Unsupported("a signature not made with SHA-256"));
        }
        let authenticated = signer.expect(der::context(0))?;
        let (message_digest, origin) = authenticated_attributes(authenticated)?;
        let signature_algorithm = signer.algorithm()?;
        let signature = signer.expect(der::OCTET_STRING)?.value;
        let enrollment_slot = match signer.optional(der::context(1))? {
            Some(unauthenticated) => enrollment_slot(unauthenticated)?,
            None => None,
        };
        signer.finish()?;

        Ok(Self {
            image_digest,
            indirect_data: indirect.value,
            authenticated: authenticated.raw,
            message_digest,
            origin,
            signer_issuer,
            signer_serial,
            signature_algorithm,
            signature,
            certificates,
            enrollment_slot,
        })
    }

    /// Checks that the signer signed this content: that the messageDigest
    /// attribute is the content's hash and that the signer's certificate's
    /// key made the signature. Returns the signer's certificate. Whether
    /// anyone trusts that certificate is for Windows to decide.
    pub(crate) fn verify_signer(&self) -> Result<Certificate<'a>, Error> {
        if Sha256::digest(self.indirect_data).as_slice() != self.message_digest {
            return Err(Error::BadSignature(
                "the signed attributes do not match the signed content",
            ));
        }
        let signer = self
            .certificates
            .iter()
            .map(|raw| Certificate::parse(raw))
            .find(|certificate| {
                certificate.as_ref().is_ok_and(|certificate| {
                    certificate.issuer == self.signer_issuer
                        && certificate.serial == self.signer_serial
                })
            })
            .ok_or(Error::BadSignature(
                "the signature does not include the signer's certificate",
            ))??;
        // The signature covers the attributes encoded as a SET.
        let mut signed = self.authenticated.to_vec();
        signed[0] = der::SET;
        x509::verify(
            signer.key,
            self.signature_algorithm,
            &signed,
            self.signature,
        )?;
        Ok(signer)
    }
}

/// The SHA-256 digest in an SpcIndirectDataContent for a PE image.
fn image_digest(indirect: Tlv<'_>) -> Result<&[u8], Error> {
    let mut fields = indirect.contents();
    let mut data = fields.expect(der::SEQUENCE)?.contents();
    if data.expect(der::OID)?.value != oid::SPC_PE_IMAGE_DATA {
        return Err(Error::Malformed("the signature does not sign a PE image"));
    }
    let mut digest_info = fields.expect(der::SEQUENCE)?.contents();
    fields.finish()?;
    if digest_info.algorithm()? != oid::SHA256 {
        return Err(Error::Unsupported("an image digest other than SHA-256"));
    }
    let digest = digest_info.expect(der::OCTET_STRING)?.value;
    digest_info.finish()?;
    if digest.len() != 32 {
        return Err(Error::Malformed("the image digest is not 32 bytes"));
    }
    Ok(digest)
}

/// The messageDigest and MeshRMM origin attributes, after checking that the
/// content type is SPC_INDIRECT_DATA and that no attribute appears twice.
fn authenticated_attributes(set: Tlv<'_>) -> Result<(&[u8], Option<&str>), Error> {
    let mut content_type = None;
    let mut message_digest = None;
    let mut origin = None;
    let mut seen: Vec<&[u8]> = Vec::new();
    let mut attributes = set.contents();
    while !attributes.is_empty() {
        let mut attribute = attributes.expect(der::SEQUENCE)?.contents();
        let kind = attribute.expect(der::OID)?.value;
        let mut values = attribute.expect(der::SET)?.contents();
        attribute.finish()?;
        if seen.contains(&kind) {
            return Err(Error::Malformed("a signed attribute appears twice"));
        }
        seen.push(kind);
        let mut single = || -> Result<Tlv<'_>, Error> {
            let value = values.read()?;
            values.finish()?;
            Ok(value)
        };
        match kind {
            oid::CONTENT_TYPE => content_type = Some(single()?.expect_tag(der::OID)?.value),
            oid::MESSAGE_DIGEST => {
                message_digest = Some(single()?.expect_tag(der::OCTET_STRING)?.value)
            }
            oid::MESHRMM_ORIGIN => {
                let value = single()?.expect_tag(der::UTF8_STRING)?.value;
                origin = Some(
                    std::str::from_utf8(value)
                        .map_err(|_| Error::Malformed("the signed origin is not UTF-8"))?,
                );
            }
            _ => {}
        }
    }
    if content_type != Some(oid::SPC_INDIRECT_DATA) {
        return Err(Error::Malformed(
            "the signed attributes name the wrong content type",
        ));
    }
    let message_digest = message_digest.ok_or(Error::Malformed(
        "the signed attributes have no message digest",
    ))?;
    Ok((message_digest, origin))
}

/// Where the enrollment slot's contents are, if the unauthenticated
/// attributes include one.
fn enrollment_slot(set: Tlv<'_>) -> Result<Option<Range<usize>>, Error> {
    let mut slot = None;
    let mut attributes = set.contents();
    while !attributes.is_empty() {
        let mut attribute = attributes.expect(der::SEQUENCE)?.contents();
        let kind = attribute.expect(der::OID)?.value;
        let mut values = attribute.expect(der::SET)?.contents();
        attribute.finish()?;
        if kind != oid::MESHRMM_ENROLLMENT {
            continue;
        }
        let value = values.expect(der::OCTET_STRING)?;
        values.finish()?;
        if slot.is_some() || value.value.len() != enrollment::SLOT_BYTES {
            return Err(Error::Malformed("the enrollment slot is malformed"));
        }
        slot = Some(value.value_offset..value.value_offset + value.value.len());
    }
    Ok(slot)
}
