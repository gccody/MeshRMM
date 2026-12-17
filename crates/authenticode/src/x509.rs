//! What an Authenticode check needs from an X.509 certificate: who issued it,
//! its serial number, whom it names, its public key, and what it may sign.
use ring::signature::{self, UnparsedPublicKey};

use crate::Error;
use crate::cms::Hash;
use crate::der::{self, Reader};
use crate::oid;

#[derive(Debug)]
pub(crate) struct Certificate<'a> {
    /// The issuer's Name, encoded.
    pub(crate) issuer: &'a [u8],
    /// The serialNumber INTEGER's contents, as the certificate encodes them,
    /// which some certificate authorities didn't make minimal.
    pub(crate) serial: &'a [u8],
    /// The subject's Name, encoded.
    pub(crate) subject: &'a [u8],
    pub(crate) key: PublicKey<'a>,
    /// The extended key usage extension, if the certificate has one.
    usage: Option<ExtendedKeyUsage<'a>>,
}

#[derive(Debug)]
struct ExtendedKeyUsage<'a> {
    critical: bool,
    purposes: Vec<&'a [u8]>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PublicKey<'a> {
    /// An RSAPublicKey, encoded.
    Rsa(&'a [u8]),
    /// An uncompressed point on P-256.
    P256(&'a [u8]),
    /// An uncompressed point on P-384.
    P384(&'a [u8]),
    /// A key this crate can't check signatures with, such as one on P-521
    /// or an Ed25519 key. A chain may still hold its certificate, for
    /// Windows to check.
    Unsupported,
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
        if serial.is_empty() {
            return Err(Error::Malformed("a certificate's serial number is empty"));
        }
        tbs.expect(der::SEQUENCE)?; // signature
        let issuer = tbs.expect(der::SEQUENCE)?.raw;
        tbs.expect(der::SEQUENCE)?; // validity
        let subject = tbs.expect(der::SEQUENCE)?.raw;
        let key = public_key(tbs.expect(der::SEQUENCE)?.contents())?;
        tbs.optional(der::context_primitive(1))?;
        tbs.optional(der::context_primitive(2))?;
        let usage = match tbs.optional(der::context(3))? {
            Some(extensions) => extended_key_usage(extensions.contents())?,
            None => None,
        };
        tbs.finish()?;
        Ok(Self {
            issuer,
            serial,
            subject,
            key,
            usage,
        })
    }

    /// The subject's common name, or else its organization.
    pub(crate) fn subject_name(&self) -> String {
        name(self.subject).unwrap_or_else(|| "an unnamed signer".to_owned())
    }

    /// Whether the certificate allows code signing: it names code signing
    /// among its extended key usages, or names none, which RFC 5280 and
    /// Windows take to allow any.
    pub(crate) fn signs_code(&self) -> bool {
        self.usage
            .as_ref()
            .is_none_or(|usage| usage.purposes.contains(&oid::CODE_SIGNING))
    }

    /// Whether the certificate is a time-stamping authority's, as RFC 3161
    /// has it: its extended key usage names time stamping and is critical.
    pub(crate) fn stamps_time(&self) -> bool {
        self.usage
            .as_ref()
            .is_some_and(|usage| usage.critical && usage.purposes.contains(&oid::TIME_STAMPING))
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
    let curve = parameters
        .filter(|parameters| parameters.tag == der::OID)
        .map(|curve| curve.value);
    Ok(match (kind, curve) {
        (oid::RSA_ENCRYPTION, _) => PublicKey::Rsa(key),
        (oid::EC_PUBLIC_KEY, Some(oid::P256)) => PublicKey::P256(key),
        (oid::EC_PUBLIC_KEY, Some(oid::P384)) => PublicKey::P384(key),
        _ => PublicKey::Unsupported,
    })
}

/// The extended key usage extension among `extensions`, if there is one.
fn extended_key_usage(mut wrapper: Reader<'_>) -> Result<Option<ExtendedKeyUsage<'_>>, Error> {
    let mut extensions = wrapper.expect(der::SEQUENCE)?.contents();
    wrapper.finish()?;
    let mut usage = None;
    while !extensions.is_empty() {
        let mut extension = extensions.expect(der::SEQUENCE)?.contents();
        let id = extension.expect(der::OID)?.value;
        let critical = extension
            .optional(der::BOOLEAN)?
            .is_some_and(|flag| flag.value.iter().any(|&byte| byte != 0));
        let value = extension.expect(der::OCTET_STRING)?.value;
        extension.finish()?;
        if id != oid::EXTENDED_KEY_USAGE {
            continue;
        }
        if usage.is_some() {
            return Err(Error::Malformed(
                "a certificate has two extended key usage extensions",
            ));
        }
        let mut purposes = Vec::new();
        let mut list = der::single(value)?.expect_tag(der::SEQUENCE)?.contents();
        while !list.is_empty() {
            purposes.push(list.expect(der::OID)?.value);
        }
        usage = Some(ExtendedKeyUsage { critical, purposes });
    }
    Ok(usage)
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

/// Checks `signature`, made with `key` over `message` hashed with `hash`,
/// under the SignerInfo's signature `algorithm`, which either names that
/// hash or leaves it to the SignerInfo.
pub(crate) fn verify(
    key: PublicKey<'_>,
    hash: Hash,
    algorithm: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    let (rsa, named) = match algorithm {
        oid::RSA_ENCRYPTION => (true, None),
        oid::SHA256_WITH_RSA => (true, Some(Hash::Sha256)),
        oid::SHA384_WITH_RSA => (true, Some(Hash::Sha384)),
        oid::SHA512_WITH_RSA => (true, Some(Hash::Sha512)),
        oid::EC_PUBLIC_KEY => (false, None),
        oid::ECDSA_WITH_SHA256 => (false, Some(Hash::Sha256)),
        oid::ECDSA_WITH_SHA384 => (false, Some(Hash::Sha384)),
        oid::ECDSA_WITH_SHA512 => (false, Some(Hash::Sha512)),
        _ => return Err(Error::Unsupported("the signature's algorithm")),
    };
    if named.is_some_and(|named| named != hash) {
        return Err(Error::Unsupported(
            "a signature algorithm whose hash isn't the signer's",
        ));
    }
    let (scheme, bytes): (&dyn signature::VerificationAlgorithm, _) = match (key, hash, rsa) {
        (PublicKey::Rsa(key), Hash::Sha256, true) => (&signature::RSA_PKCS1_2048_8192_SHA256, key),
        (PublicKey::Rsa(key), Hash::Sha384, true) => (&signature::RSA_PKCS1_2048_8192_SHA384, key),
        (PublicKey::Rsa(key), Hash::Sha512, true) => (&signature::RSA_PKCS1_2048_8192_SHA512, key),
        (PublicKey::P256(key), Hash::Sha256, false) => (&signature::ECDSA_P256_SHA256_ASN1, key),
        (PublicKey::P256(key), Hash::Sha384, false) => (&signature::ECDSA_P256_SHA384_ASN1, key),
        (PublicKey::P384(key), Hash::Sha256, false) => (&signature::ECDSA_P384_SHA256_ASN1, key),
        (PublicKey::P384(key), Hash::Sha384, false) => (&signature::ECDSA_P384_SHA384_ASN1, key),
        _ => {
            return Err(Error::Unsupported(
                "the signer's key or signature algorithm",
            ));
        }
    };
    UnparsedPublicKey::new(scheme, bytes)
        .verify(message, signature)
        .map_err(|_| Error::BadSignature("the signer's signature does not verify"))
}
