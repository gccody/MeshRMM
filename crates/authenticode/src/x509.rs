//! What an Authenticode check needs from an X.509 certificate: who issued it,
//! its serial number, whom it names, when it's valid, its public key, what it
//! may sign, and its issuer's signature of it.
use ring::signature::{self, UnparsedPublicKey};

use crate::Error;
use crate::cms::Hash;
use crate::der::{self, Reader, Tlv};
use crate::oid;
use crate::time;

#[cfg(test)]
thread_local! {
    /// How many signatures this thread has checked, for tests of how much
    /// work a check does.
    pub(crate) static SIGNATURE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug)]
pub(crate) struct Certificate<'a> {
    /// The whole certificate, encoded.
    pub(crate) raw: &'a [u8],
    /// The TBSCertificate, encoded: what its issuer signed.
    tbs: &'a [u8],
    /// The issuer's Name, encoded.
    pub(crate) issuer: &'a [u8],
    /// The serialNumber INTEGER's contents, as the certificate encodes them,
    /// which some certificate authorities didn't make minimal: compare them
    /// with [`same_serial`].
    pub(crate) serial: &'a [u8],
    /// The subject's Name, encoded.
    pub(crate) subject: &'a [u8],
    /// When it starts and stops being valid, in seconds since the Unix
    /// epoch, if its times are written as RFC 5280 has them. A chain may
    /// hold a certificate with other times, for Windows to check.
    validity: Option<(i64, i64)>,
    pub(crate) key: PublicKey<'a>,
    /// The algorithm of the issuer's signature, and the signature.
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    /// The extended key usage extension, if the certificate has one.
    usage: Option<ExtendedKeyUsage<'a>>,
    /// Whether its basic constraints make it a certificate authority.
    authority: bool,
    /// How many certificate authorities its basic constraints allow below
    /// it in a chain, if they limit them (`pathLenConstraint`).
    pub(crate) path_length: Option<u64>,
    /// Whether its key usage extension allows signing certificates, if it
    /// has one.
    signs_certificates: Option<bool>,
}

/// Whether the serial numbers `left` and `right`, INTEGER contents, are the
/// same number. Windows finds a signer's certificate by comparing them as
/// numbers (`CertCompareIntegerBlob`), so this does too: two certificates
/// whose serials differ only in redundant leading bytes are the same
/// signer's to both, and a signature with both is refused.
pub(crate) fn same_serial(left: &[u8], right: &[u8]) -> bool {
    minimal(left) == minimal(right)
}

/// The INTEGER contents `value` without the leading bytes a minimal
/// encoding leaves out: a 0x00 before a byte below 0x80, or a 0xFF before
/// one of 0x80 or more.
fn minimal(mut value: &[u8]) -> &[u8] {
    while let [first, second, ..] = value {
        if (*first == 0x00 && *second < 0x80) || (*first == 0xff && *second >= 0x80) {
            value = &value[1..];
        } else {
            break;
        }
    }
    value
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
        let tbs_element = certificate_fields.expect(der::SEQUENCE)?;
        let signature_algorithm = certificate_fields
            .expect(der::SEQUENCE)?
            .contents()
            .expect(der::OID)?
            .value;
        let signature = match certificate_fields.expect(der::BIT_STRING)?.value {
            [0, signature @ ..] => signature,
            _ => {
                return Err(Error::Malformed(
                    "a certificate's signature has unused bits",
                ));
            }
        };
        certificate_fields.finish()?;

        let mut tbs = tbs_element.contents();
        tbs.optional(der::context(0))?; // version
        let serial = tbs.expect(der::INTEGER)?.value;
        if serial.is_empty() {
            return Err(Error::Malformed("a certificate's serial number is empty"));
        }
        tbs.expect(der::SEQUENCE)?; // signature
        let issuer = tbs.expect(der::SEQUENCE)?.raw;
        let mut validity = tbs.expect(der::SEQUENCE)?.contents();
        let (not_before, not_after) = (validity.read()?, validity.read()?);
        validity.finish()?;
        let subject = tbs.expect(der::SEQUENCE)?.raw;
        let key = public_key(tbs.expect(der::SEQUENCE)?.contents())?;
        tbs.optional(der::context_primitive(1))?;
        tbs.optional(der::context_primitive(2))?;
        let extensions = match tbs.optional(der::context(3))? {
            Some(extensions) => Extensions::parse(extensions.contents())?,
            None => Extensions::default(),
        };
        tbs.finish()?;
        Ok(Self {
            raw,
            tbs: tbs_element.raw,
            issuer,
            serial,
            subject,
            validity: read_time(not_before).zip(read_time(not_after)),
            key,
            signature_algorithm,
            signature,
            usage: extensions.usage,
            authority: extensions.authority,
            path_length: extensions.path_length,
            signs_certificates: extensions.signs_certificates,
        })
    }

    /// Whether the certificate is valid at `time`, in seconds since the Unix
    /// epoch: not if its times can't be read.
    pub(crate) fn valid_at(&self, time: i64) -> bool {
        self.validity
            .is_some_and(|(from, until)| (from..=until).contains(&time))
    }

    /// When the certificate is valid, for messages.
    pub(crate) fn dates(&self) -> String {
        match self.validity {
            Some((from, until)) => format!(
                "valid from {} until {}",
                time::readable(from),
                time::readable(until)
            ),
            None => "valid at times this check can't read".to_owned(),
        }
    }

    /// Checks that `issuer` issued this certificate: that it's the issuer
    /// this certificate names, a certificate authority that may sign
    /// certificates, and that its key made this certificate's signature.
    /// Whether the issuer is trusted is for its caller to decide.
    pub(crate) fn check_issued_by(&self, issuer: &Certificate<'_>) -> Result<(), Error> {
        if self.issuer != issuer.subject {
            return Err(Error::BadSignature(
                "a certificate names another issuer than the one checked",
            ));
        }
        if !issuer.authority || issuer.signs_certificates == Some(false) {
            return Err(Error::BadSignature(
                "a certificate's issuer is not a certificate authority",
            ));
        }
        let hash = match self.signature_algorithm {
            oid::SHA256_WITH_RSA | oid::ECDSA_WITH_SHA256 => Hash::Sha256,
            oid::SHA384_WITH_RSA | oid::ECDSA_WITH_SHA384 => Hash::Sha384,
            oid::SHA512_WITH_RSA | oid::ECDSA_WITH_SHA512 => Hash::Sha512,
            _ => {
                return Err(Error::Unsupported(
                    "a certificate signature algorithm other than RSA or ECDSA with SHA-2",
                ));
            }
        };
        verify(
            issuer.key,
            hash,
            self.signature_algorithm,
            self.tbs,
            self.signature,
        )
        .map_err(|error| match error {
            Error::BadSignature(_) => Error::BadSignature("a certificate's issuer did not sign it"),
            other => other,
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

    /// Whether a certificate authority's extended key usage, if it has one,
    /// lets what it issues stamp time, as Windows requires of every authority
    /// in a timestamp's chain.
    pub(crate) fn may_stamp_time(&self) -> bool {
        self.usage.as_ref().is_none_or(|usage| {
            usage.purposes.iter().any(|&purpose| {
                purpose == oid::TIME_STAMPING || purpose == oid::ANY_EXTENDED_KEY_USAGE
            })
        })
    }
}

/// What a certificate's extensions say, of what this crate reads.
#[derive(Default)]
struct Extensions<'a> {
    usage: Option<ExtendedKeyUsage<'a>>,
    authority: bool,
    path_length: Option<u64>,
    signs_certificates: Option<bool>,
}

impl<'a> Extensions<'a> {
    fn parse(mut wrapper: Reader<'a>) -> Result<Self, Error> {
        let mut extensions = wrapper.expect(der::SEQUENCE)?.contents();
        wrapper.finish()?;
        let mut read = Self::default();
        let (mut usage_seen, mut constraints_seen, mut key_usage_seen) = (false, false, false);
        while !extensions.is_empty() {
            let mut extension = extensions.expect(der::SEQUENCE)?.contents();
            let id = extension.expect(der::OID)?.value;
            let critical = extension
                .optional(der::BOOLEAN)?
                .is_some_and(|flag| flag.value.iter().any(|&byte| byte != 0));
            let value = extension.expect(der::OCTET_STRING)?.value;
            extension.finish()?;
            // Only these are read: a chain may hold certificates with others this crate can't.
            let seen = match id {
                oid::EXTENDED_KEY_USAGE => {
                    let mut purposes = Vec::new();
                    let mut list = der::single(value)?.expect_tag(der::SEQUENCE)?.contents();
                    while !list.is_empty() {
                        purposes.push(list.expect(der::OID)?.value);
                    }
                    read.usage = Some(ExtendedKeyUsage { critical, purposes });
                    &mut usage_seen
                }
                oid::BASIC_CONSTRAINTS => {
                    let mut constraints = der::single(value)?.expect_tag(der::SEQUENCE)?.contents();
                    read.authority = constraints
                        .optional(der::BOOLEAN)?
                        .is_some_and(|flag| flag.value.iter().any(|&byte| byte != 0));
                    read.path_length = constraints
                        .optional(der::INTEGER)?
                        .map(|limit| path_length(limit.value));
                    constraints.finish()?;
                    &mut constraints_seen
                }
                oid::KEY_USAGE => {
                    // keyCertSign is bit 5, counting from the most significant bit of the byte
                    // after the count of unused bits.
                    let bits = der::single(value)?.expect_tag(der::BIT_STRING)?.value;
                    read.signs_certificates =
                        Some(bits.get(1).is_some_and(|byte| byte & 0x04 != 0));
                    &mut key_usage_seen
                }
                _ => continue,
            };
            if std::mem::replace(seen, true) {
                return Err(Error::Malformed("a certificate has an extension twice"));
            }
        }
        Ok(read)
    }
}

/// A pathLenConstraint's value, the INTEGER's contents. One larger than a
/// `u64` allows as many as a `u64` counts; a negative one, which RFC 5280
/// doesn't allow, allows none.
fn path_length(value: &[u8]) -> u64 {
    if value.first().is_none_or(|first| first & 0x80 != 0) {
        return 0;
    }
    let significant = &value[value.iter().take_while(|&&byte| byte == 0).count()..];
    if significant.len() > 8 {
        return u64::MAX;
    }
    significant
        .iter()
        .fold(0, |limit, &byte| (limit << 8) | u64::from(byte))
}

/// The time a certificate's validity holds, `time`, in seconds since the
/// Unix epoch, if it's a UTCTime or GeneralizedTime as RFC 5280 writes them.
fn read_time(time: Tlv<'_>) -> Option<i64> {
    let text = std::str::from_utf8(time.value).ok()?;
    match time.tag {
        der::UTC_TIME => time::utc_time(text),
        der::GENERALIZED_TIME => time::generalized_time(text),
        _ => None,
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
    #[cfg(test)]
    SIGNATURE_CHECKS.with(|checks| checks.set(checks.get() + 1));
    UnparsedPublicKey::new(scheme, bytes)
        .verify(message, signature)
        .map_err(|_| Error::BadSignature("the signer's signature does not verify"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_path_length_constraints() {
        for (value, limit) in [
            (&[0x00][..], 0),
            (&[0x02], 2),
            (&[0x00, 0x80], 128),
            (&[0x00, 0x00, 0x01], 1),
            (&[0x01, 0x02], 258),
            (
                &[0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
                i64::MAX as u64,
            ),
            (&[0x01, 0, 0, 0, 0, 0, 0, 0, 0], u64::MAX),
            // Negative, and empty: neither allows any.
            (&[0xff], 0),
            (&[0x80, 0x01], 0),
            (&[], 0),
        ] {
            assert_eq!(path_length(value), limit, "{value:02x?}");
        }
    }

    #[test]
    fn serial_numbers_are_the_same_as_numbers() {
        for (left, right) in [
            (&[0x12][..], &[0x12][..]),
            (&[0x00, 0x12], &[0x12]),
            (&[0x00, 0x00, 0x12], &[0x00, 0x12]),
            (&[0x00, 0x80], &[0x00, 0x80]),
            (&[0xff, 0x80], &[0x80]),
            (&[0xff, 0xff, 0x80, 0x01], &[0x80, 0x01]),
            (&[0x00], &[0x00, 0x00]),
        ] {
            assert!(same_serial(left, right), "{left:02x?} {right:02x?}");
            assert!(same_serial(right, left), "{right:02x?} {left:02x?}");
        }
        for (left, right) in [
            // 128 and -128.
            (&[0x00, 0x80][..], &[0x80][..]),
            // 255 and -1.
            (&[0x00, 0xff], &[0xff]),
            (&[0x12], &[0x13]),
            (&[0x01, 0x12], &[0x12]),
            (&[0xff, 0x12], &[0x12]),
        ] {
            assert!(!same_serial(left, right), "{left:02x?} {right:02x?}");
        }
    }
}
