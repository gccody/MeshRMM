//! Reading and checking CMS (PKCS #7) SignedData with one signer: an
//! Authenticode signature, and the RFC 3161 timestamp token in one.
use std::collections::BTreeMap;
use std::ops::Range;

use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::der::{self, Reader, Tlv};
use crate::x509::{self, Certificate};
use crate::{Error, enrollment, oid};

/// A hash a signer may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hash {
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    pub(crate) fn of(algorithm: &[u8]) -> Result<Self, Error> {
        match algorithm {
            oid::SHA256 => Ok(Self::Sha256),
            oid::SHA384 => Ok(Self::Sha384),
            oid::SHA512 => Ok(Self::Sha512),
            _ => Err(Error::Unsupported("a digest algorithm other than SHA-2")),
        }
    }

    pub(crate) fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
        }
    }
}

/// SignedData with one signer, parsed but not checked.
#[derive(Debug)]
pub(crate) struct SignedData<'a> {
    /// The type of what it signs.
    pub(crate) content_type: &'a [u8],
    /// What it signs: the one element its encapsulated content holds.
    pub(crate) content: Tlv<'a>,
    /// The certificates it carries, encoded, in its order.
    pub(crate) certificates: Vec<&'a [u8]>,
    pub(crate) signer: SignerInfo<'a>,
}

/// A SignerInfo, parsed but not checked.
#[derive(Debug)]
pub(crate) struct SignerInfo<'a> {
    /// The signer's certificate's issuer and serial number.
    issuer: &'a [u8],
    serial: &'a [u8],
    pub(crate) hash: Hash,
    /// The authenticated attributes' encoding, as `[0]`.
    authenticated: &'a [u8],
    /// The authenticated attributes' values, by type: each type appears once.
    attributes: BTreeMap<&'a [u8], Tlv<'a>>,
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    /// The unauthenticated attributes, `[1]`, if there are any.
    pub(crate) unauthenticated: Option<Tlv<'a>>,
}

impl<'a> SignedData<'a> {
    /// Parses the ContentInfo `input`, whose first byte is at `offset` in
    /// the outermost input.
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

        // 1 as PKCS #7 has it, which Authenticode follows; 3 as CMS has it
        // for content other than data, which timestamps follow.
        if !matches!(signed_data.small_integer()?, 1 | 3) {
            return Err(Error::Unsupported("a SignedData version other than 1 or 3"));
        }
        // The digest algorithms: the SignerInfo names its own.
        signed_data.expect(der::SET)?;
        let mut encapsulated = signed_data.expect(der::SEQUENCE)?.contents();
        let content_type = encapsulated.expect(der::OID)?.value;
        let mut explicit = encapsulated.expect(der::context(0))?.contents();
        encapsulated.finish()?;
        let content = explicit.read()?;
        explicit.finish()?;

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
        let signer = SignerInfo::parse(signer_infos.expect(der::SEQUENCE)?)?;
        if !signer_infos.is_empty() {
            return Err(Error::Unsupported("a signature with more than one signer"));
        }
        Ok(Self {
            content_type,
            content,
            certificates,
            signer,
        })
    }

    /// Checks that the signer signed this content, `hashed` being the bytes
    /// its messageDigest attribute hashes, and that its contentType
    /// attribute names the content's type; returns the signer's certificate.
    /// Whether anyone trusts that certificate is for Windows to decide.
    pub(crate) fn verify(&self, hashed: &[u8]) -> Result<Certificate<'a>, Error> {
        let signer = &self.signer;
        let content_type = signer
            .attribute(oid::CONTENT_TYPE)?
            .map(|value| value.expect_tag(der::OID))
            .transpose()?;
        if content_type.map(|value| value.value) != Some(self.content_type) {
            return Err(Error::BadSignature(
                "the signed attributes name another content type",
            ));
        }
        let message_digest = signer
            .attribute(oid::MESSAGE_DIGEST)?
            .ok_or(Error::Malformed(
                "the signed attributes have no message digest",
            ))?
            .expect_tag(der::OCTET_STRING)?
            .value;
        if signer.hash.digest(hashed) != message_digest {
            return Err(Error::BadSignature(
                "the signed attributes do not match the signed content",
            ));
        }
        let certificate = self.signer_certificate()?;
        // The signature covers the attributes encoded as a SET.
        let mut signed = signer.authenticated.to_vec();
        signed[0] = der::SET;
        x509::verify(
            certificate.key,
            signer.hash,
            signer.signature_algorithm,
            &signed,
            signer.signature,
        )?;
        Ok(certificate)
    }

    /// The certificate the SignerInfo names by its issuer and serial number:
    /// one certificate, though it may appear more than once. Serial numbers
    /// are compared as numbers, as Windows compares them, so this finds the
    /// certificate Windows finds, and refuses a signature where Windows
    /// could pick another. Unchecked.
    pub(crate) fn signer_certificate(&self) -> Result<Certificate<'a>, Error> {
        let mut found: Option<&[u8]> = None;
        for &raw in &self.certificates {
            let Some((issuer, serial)) = issuer_and_serial(raw) else {
                continue;
            };
            if issuer != self.signer.issuer || !x509::same_serial(serial, self.signer.serial) {
                continue;
            }
            if found.is_some_and(|found| found != raw) {
                return Err(Error::Malformed(
                    "two certificates have the signer's issuer and serial number",
                ));
            }
            found = Some(raw);
        }
        Certificate::parse(found.ok_or(Error::BadSignature(
            "the signature does not include the signer's certificate",
        ))?)
    }
}

impl<'a> SignerInfo<'a> {
    fn parse(signer_info: Tlv<'a>) -> Result<Self, Error> {
        let mut fields = signer_info.contents();
        // Version 3 names the signer by its key identifier instead.
        if fields.small_integer()? != 1 {
            return Err(Error::Unsupported("a SignerInfo version other than 1"));
        }
        let mut issuer_and_serial = fields.expect(der::SEQUENCE)?.contents();
        let issuer = issuer_and_serial.expect(der::SEQUENCE)?.raw;
        let serial = issuer_and_serial.expect(der::INTEGER)?.value;
        issuer_and_serial.finish()?;
        let hash = Hash::of(fields.algorithm()?)?;
        let authenticated = fields.expect(der::context(0))?;
        let attributes = attributes(authenticated)?;
        // Its parameters, if any, are checked when it's used.
        let signature_algorithm = fields
            .expect(der::SEQUENCE)?
            .contents()
            .expect(der::OID)?
            .value;
        let signature = fields.expect(der::OCTET_STRING)?.value;
        let unauthenticated = fields.optional(der::context(1))?;
        fields.finish()?;
        Ok(Self {
            issuer,
            serial,
            hash,
            authenticated: authenticated.raw,
            attributes,
            signature_algorithm,
            signature,
            unauthenticated,
        })
    }

    /// The single value of the authenticated attribute `kind`, if the
    /// signer has it.
    pub(crate) fn attribute(&self, kind: &[u8]) -> Result<Option<Tlv<'a>>, Error> {
        let Some(values) = self.attributes.get(kind) else {
            return Ok(None);
        };
        let mut values = values.contents();
        let value = values.read()?;
        values.finish()?;
        Ok(Some(value))
    }
}

/// The authenticated attributes in `set`, by type, after checking that no
/// type appears twice.
fn attributes(set: Tlv<'_>) -> Result<BTreeMap<&[u8], Tlv<'_>>, Error> {
    let mut by_type = BTreeMap::new();
    let mut attributes = set.contents();
    while !attributes.is_empty() {
        let mut attribute = attributes.expect(der::SEQUENCE)?.contents();
        let kind = attribute.expect(der::OID)?.value;
        let values = attribute.expect(der::SET)?;
        attribute.finish()?;
        if by_type.insert(kind, values).is_some() {
            return Err(Error::Malformed("a signed attribute appears twice"));
        }
    }
    Ok(by_type)
}

/// A certificate's issuer and serial number, read no further than that, so
/// a certificate this crate can't otherwise read can still be found.
fn issuer_and_serial(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut certificate = der::single(raw).ok()?.contents();
    let mut tbs = certificate.expect(der::SEQUENCE).ok()?.contents();
    tbs.optional(der::context(0)).ok()?; // version
    let serial = tbs.expect(der::INTEGER).ok()?.value;
    tbs.expect(der::SEQUENCE).ok()?; // signature
    let issuer = tbs.expect(der::SEQUENCE).ok()?.raw;
    Some((issuer, serial))
}

/// An Authenticode signature, parsed but not checked.
#[derive(Debug)]
pub(crate) struct Authenticode<'a> {
    signed_data: SignedData<'a>,
    /// The image digest the signature claims.
    pub(crate) image_digest: &'a [u8],
    /// The origin of the MeshRMM server that signed, if one did.
    pub(crate) origin: Option<&'a str>,
    /// The enrollment slot's contents, by where they are in the input.
    pub(crate) enrollment_slot: Option<Range<usize>>,
}

impl<'a> Authenticode<'a> {
    /// Parses the ContentInfo `input`, whose first byte is at `offset` in
    /// the file.
    pub(crate) fn parse(input: &'a [u8], offset: usize) -> Result<Self, Error> {
        let signed_data = SignedData::parse(input, offset)?;
        if signed_data.content_type != oid::SPC_INDIRECT_DATA {
            return Err(Error::Malformed("the signature does not sign a PE image"));
        }
        let image_digest = image_digest(signed_data.content.expect_tag(der::SEQUENCE)?)?;
        if signed_data.signer.hash != Hash::Sha256 {
            return Err(Error::Unsupported("a signature not made with SHA-256"));
        }
        let origin = match signed_data.signer.attribute(oid::MESHRMM_ORIGIN)? {
            Some(value) => Some(
                std::str::from_utf8(value.expect_tag(der::UTF8_STRING)?.value)
                    .map_err(|_| Error::Malformed("the signed origin is not UTF-8"))?,
            ),
            None => None,
        };
        let enrollment_slot = match signed_data.signer.unauthenticated {
            Some(unauthenticated) => enrollment_slot(unauthenticated)?,
            None => None,
        };
        Ok(Self {
            signed_data,
            image_digest,
            origin,
            enrollment_slot,
        })
    }

    /// Checks that the signer signed this image digest and origin: that the
    /// messageDigest attribute is the hash of the SpcIndirectDataContent's
    /// contents octets, as Authenticode has it, and that the signer's
    /// certificate's key made the signature. Returns that certificate.
    pub(crate) fn verify_signer(&self) -> Result<Certificate<'a>, Error> {
        self.signed_data.verify(self.signed_data.content.value)
    }

    /// The signer's certificate, unchecked.
    pub(crate) fn signer_certificate(&self) -> Result<Certificate<'a>, Error> {
        self.signed_data.signer_certificate()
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
