//! What an Authenticode check needs from an X.509 certificate: who issued it,
//! its serial number, whom it names, and its public key.
use ring::signature::{self, UnparsedPublicKey};

use crate::Error;
use crate::der::{self, Reader};
use crate::oid;

#[derive(Debug)]
pub(crate) struct Certificate<'a> {
    /// The issuer's Name, encoded.
    pub(crate) issuer: &'a [u8],
    /// The serialNumber INTEGER's contents.
    pub(crate) serial: &'a [u8],
    /// The subject's Name, encoded.
    pub(crate) subject: &'a [u8],
    pub(crate) key: PublicKey<'a>,
    pub(crate) code_signing: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PublicKey<'a> {
    /// An RSAPublicKey, encoded.
    Rsa(&'a [u8]),
    /// An uncompressed point on P-256.
    P256(&'a [u8]),
    /// An uncompressed point on P-384.
    P384(&'a [u8]),
}

impl<'a> Certificate<'a> {
    pub(crate) fn parse(raw: &'a [u8]) -> Result<Self, Error> {
        let certificate = der::single(raw)?.expect_tag(der::SEQUENCE)?;
        let mut certificate_fields = certificate.contents();
        let mut tbs = certificate_fields.expect(der::SEQUENCE)?.contents();
        certificate_fields.read()?; // signatureAlgorithm
        certificate_fields.expect(der::BIT_STRING)?;
        certificate_fields.finish()?;

        tbs.optional(der::context(0))?; // version
        let serial = tbs.expect(der::INTEGER)?.value;
        der::check_integer(serial)?;
        tbs.expect(der::SEQUENCE)?; // signature
        let issuer = tbs.expect(der::SEQUENCE)?.raw;
        tbs.expect(der::SEQUENCE)?; // validity
        let subject = tbs.expect(der::SEQUENCE)?.raw;
        let key = public_key(tbs.expect(der::SEQUENCE)?.contents())?;
        tbs.optional(der::context_primitive(1))?;
        tbs.optional(der::context_primitive(2))?;
        let code_signing = match tbs.optional(der::context(3))? {
            Some(extensions) => has_code_signing_usage(extensions.contents())?,
            None => false,
        };
        tbs.finish()?;
        Ok(Self {
            issuer,
            serial,
            subject,
            key,
            code_signing,
        })
    }

    /// The subject's common name, or else its organization.
    pub(crate) fn subject_name(&self) -> String {
        name(self.subject).unwrap_or_else(|| "an unnamed signer".to_owned())
    }
}

fn public_key(mut info: Reader<'_>) -> Result<PublicKey<'_>, Error> {
    let mut algorithm = info.expect(der::SEQUENCE)?.contents();
    let kind = algorithm.expect(der::OID)?.value;
    let parameters = if algorithm.is_empty() {
        None
    } else {
        Some(algorithm.read()?)
    };
    algorithm.finish()?;
    let bits = info.expect(der::BIT_STRING)?.value;
    info.finish()?;
    let key = match bits {
        [0, key @ ..] => key,
        _ => return Err(Error::Malformed("a public key has unused bits")),
    };
    match (kind, parameters) {
        (oid::RSA_ENCRYPTION, _) => Ok(PublicKey::Rsa(key)),
        (oid::EC_PUBLIC_KEY, Some(curve)) if curve.tag == der::OID => match curve.value {
            oid::P256 => Ok(PublicKey::P256(key)),
            oid::P384 => Ok(PublicKey::P384(key)),
            _ => Err(Error::Unsupported(
                "an elliptic curve other than P-256 or P-384",
            )),
        },
        _ => Err(Error::Unsupported(
            "a public key that is neither RSA nor ECDSA",
        )),
    }
}

/// Whether the extensions include an extended key usage that allows code
/// signing.
fn has_code_signing_usage(mut wrapper: Reader<'_>) -> Result<bool, Error> {
    let mut extensions = wrapper.expect(der::SEQUENCE)?.contents();
    wrapper.finish()?;
    while !extensions.is_empty() {
        let mut extension = extensions.expect(der::SEQUENCE)?.contents();
        let id = extension.expect(der::OID)?.value;
        extension.optional(der::BOOLEAN)?;
        let value = extension.expect(der::OCTET_STRING)?.value;
        extension.finish()?;
        if id == oid::EXTENDED_KEY_USAGE {
            let mut usages = der::single(value)?.expect_tag(der::SEQUENCE)?.contents();
            while !usages.is_empty() {
                if usages.expect(der::OID)?.value == oid::CODE_SIGNING {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
    }
    Ok(false)
}

/// The common name in the encoded Name `name`, or else its organization.
pub(crate) fn name(encoded: &[u8]) -> Option<String> {
    let mut common_name = None;
    let mut organization = None;
    let mut rdns = der::single(encoded).ok()?.contents();
    while !rdns.is_empty() {
        let mut attributes = rdns.expect(der::SET).ok()?.contents();
        while !attributes.is_empty() {
            let mut attribute = attributes.expect(der::SEQUENCE).ok()?.contents();
            let kind = attribute.expect(der::OID).ok()?.value;
            let value = attribute.read().ok()?;
            let text = match value.tag {
                der::UTF8_STRING | der::PRINTABLE_STRING | der::IA5_STRING => {
                    String::from_utf8(value.value.to_vec()).ok()
                }
                der::BMP_STRING => {
                    let units: Vec<u16> = value
                        .value
                        .chunks_exact(2)
                        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                        .collect();
                    String::from_utf16(&units).ok()
                }
                _ => None,
            };
            match kind {
                oid::COMMON_NAME => common_name = common_name.or(text),
                oid::ORGANIZATION => organization = organization.or(text),
                _ => {}
            }
        }
    }
    common_name.or(organization)
}

/// Checks `signature`, made with `key` under the SignerInfo's
/// `algorithm` (with SHA-256), over `message`.
pub(crate) fn verify(
    key: PublicKey<'_>,
    algorithm: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    let scheme: &dyn signature::VerificationAlgorithm = match (key, algorithm) {
        (PublicKey::Rsa(_), oid::RSA_ENCRYPTION | oid::SHA256_WITH_RSA) => {
            &signature::RSA_PKCS1_2048_8192_SHA256
        }
        (PublicKey::P256(_), oid::ECDSA_WITH_SHA256 | oid::EC_PUBLIC_KEY) => {
            &signature::ECDSA_P256_SHA256_ASN1
        }
        (PublicKey::P384(_), oid::ECDSA_WITH_SHA256 | oid::EC_PUBLIC_KEY) => {
            &signature::ECDSA_P384_SHA256_ASN1
        }
        _ => return Err(Error::Unsupported("the signature's algorithm")),
    };
    let (PublicKey::Rsa(bytes) | PublicKey::P256(bytes) | PublicKey::P384(bytes)) = key;
    UnparsedPublicKey::new(scheme, bytes)
        .verify(message, signature)
        .map_err(|_| Error::BadSignature("the signer's signature does not verify"))
}
