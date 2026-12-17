//! Building an Authenticode signature around a signature value that a key,
//! wherever it lives, makes over [`ToBeSigned::message`].
use sha2::{Digest, Sha256};

use crate::cms::Hash;
use crate::der;
use crate::x509::{self, Certificate, PublicKey};
use crate::{Error, enrollment, oid};

/// What a MeshRMM server's signature says besides the image's digest.
#[derive(Clone, Copy, Debug, Default)]
pub struct Statement<'a> {
    /// The origin of the server that signed the build, which only that
    /// server's builds name. A signed Agent works only with that server.
    pub origin: Option<&'a str>,
    /// The program's name, which Windows shows when the program asks to run
    /// as an administrator.
    pub program_name: Option<&'a str>,
    /// Whether to add an empty enrollment slot, which an Agent installer
    /// is made from.
    pub enrollment_slot: bool,
}

/// The authenticated part of a signature, waiting for the signature value.
#[derive(Clone, Debug)]
pub struct ToBeSigned {
    /// The SpcIndirectDataContent.
    indirect_data: Vec<u8>,
    /// The authenticated attributes, encoded as the SET the key signs.
    attributes: Vec<u8>,
    enrollment_slot: bool,
}

impl ToBeSigned {
    /// Describes a signature of the PE image whose Authenticode digest is
    /// `image_digest` (see [`crate::image_digest`]).
    pub fn new(image_digest: &[u8; 32], statement: &Statement<'_>) -> Self {
        Self::naming(image_digest, statement, oid::SPC_INDIRECT_DATA)
    }

    /// [`ToBeSigned::new`] with a contentType attribute naming
    /// `content_type`, which only tests name wrongly.
    pub(crate) fn naming(
        image_digest: &[u8; 32],
        statement: &Statement<'_>,
        content_type: &[u8],
    ) -> Self {
        // SpcPeImageData with no flags and the file link every signing tool
        // writes, which Windows ignores.
        let obsolete = der::tlv(
            der::context(0),
            &der::tlv(
                der::context(2),
                &der::tlv(der::context_primitive(0), &der::bmp("<<<Obsolete>>>")),
            ),
        );
        let pe_image_data = der::sequence(&[&[der::BIT_STRING, 1, 0], &obsolete]);
        let indirect_data = der::sequence(&[
            &der::sequence(&[&der::oid(oid::SPC_PE_IMAGE_DATA), &pe_image_data]),
            &der::sequence(&[
                &der::algorithm_with_null(oid::SHA256),
                &der::tlv(der::OCTET_STRING, image_digest),
            ]),
        ]);
        // The messageDigest attribute hashes the content's contents octets.
        let contents = der::single(&indirect_data)
            .expect("the content was just encoded")
            .value;
        let attribute = |kind: &[u8], value: &[u8]| {
            der::sequence(&[&der::oid(kind), &der::tlv(der::SET, value)])
        };
        let opus_info = match statement.program_name {
            Some(name) => der::sequence(&[&der::tlv(
                der::context(0),
                &der::tlv(der::context_primitive(0), &der::bmp(name)),
            )]),
            None => der::sequence(&[]),
        };
        let mut attributes = vec![
            attribute(oid::CONTENT_TYPE, &der::oid(content_type)),
            attribute(
                oid::SPC_STATEMENT_TYPE,
                &der::sequence(&[&der::oid(oid::SPC_INDIVIDUAL_CODE_SIGNING)]),
            ),
            attribute(oid::SPC_SP_OPUS_INFO, &opus_info),
            attribute(
                oid::MESSAGE_DIGEST,
                &der::tlv(der::OCTET_STRING, &Sha256::digest(contents)),
            ),
        ];
        if let Some(origin) = statement.origin {
            attributes.push(attribute(
                oid::MESHRMM_ORIGIN,
                &der::tlv(der::UTF8_STRING, origin.as_bytes()),
            ));
        }
        Self {
            indirect_data,
            attributes: der::set_of(der::SET, attributes),
            enrollment_slot: statement.enrollment_slot,
        }
    }

    /// What the key signs: the authenticated attributes' DER encoding.
    pub fn message(&self) -> &[u8] {
        &self.attributes
    }

    /// The SHA-256 digest of [`ToBeSigned::message`], for a key that signs
    /// a digest it's given.
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(&self.attributes).into()
    }

    /// The signature: a PKCS #7 SignedData for [`crate::embed`], made from
    /// `signature`, the signer's signature of [`ToBeSigned::message`] (PKCS
    /// #1 v1.5 for RSA, DER for ECDSA, with SHA-256), the signer's
    /// certificate chain `certificates`, in any order, and the RFC 3161
    /// `timestamp` token of `signature` (see [`crate::timestamp`]).
    ///
    /// The signer is the certificate whose key made `signature`, and it must
    /// allow code signing, so a key and certificate that don't belong
    /// together fail here rather than on the computers running the build.
    /// The rest of the chain goes in as it is, for Windows to check, even
    /// certificates this crate can't read.
    pub fn finish(
        &self,
        certificates: &[Vec<u8>],
        signature: &[u8],
        timestamp: Option<&[u8]>,
    ) -> Result<Vec<u8>, Error> {
        for certificate in certificates {
            if der::single(certificate).is_ok_and(|element| element.tag == der::SEQUENCE) {
                continue;
            }
            return Err(Error::Malformed("a certificate of the chain is not DER"));
        }
        let signer = certificates
            .iter()
            .filter_map(|certificate| Certificate::parse(certificate).ok())
            .find(|certificate| {
                x509::verify(
                    certificate.key,
                    Hash::Sha256,
                    signature_algorithm(certificate.key),
                    &self.attributes,
                    signature,
                )
                .is_ok()
            })
            .ok_or(Error::BadSignature(
                "no certificate given has the key that made the signature",
            ))?;
        if !signer.signs_code() {
            return Err(Error::BadSignature(
                "the signing certificate does not allow code signing",
            ));
        }
        let content_info = self.assemble(&signer, certificates, signature, timestamp);
        crate::cms::Authenticode::parse(&content_info, 0)?.verify_signer()?;
        Ok(content_info)
    }

    /// The SignedData that `signer`, one of `certificates`, signs with
    /// `signature`, unchecked.
    pub(crate) fn assemble(
        &self,
        signer: &Certificate<'_>,
        certificates: &[Vec<u8>],
        signature: &[u8],
        timestamp: Option<&[u8]>,
    ) -> Vec<u8> {
        let algorithm = match signer.key {
            PublicKey::Rsa(_) => der::algorithm_with_null(oid::RSA_ENCRYPTION),
            _ => der::algorithm_without_parameters(oid::ECDSA_WITH_SHA256),
        };
        let mut authenticated = self.attributes.clone();
        authenticated[0] = der::context(0);
        let mut unauthenticated = Vec::new();
        if let Some(token) = timestamp {
            unauthenticated.push(der::sequence(&[
                &der::oid(oid::RFC3161_TIMESTAMP),
                &der::tlv(der::SET, token),
            ]));
        }
        if self.enrollment_slot {
            unauthenticated.push(enrollment::empty_attribute());
        }
        let mut signer_info = vec![
            der::small_integer(1),
            der::sequence(&[signer.issuer, &der::tlv(der::INTEGER, signer.serial)]),
            der::algorithm_with_null(oid::SHA256),
            authenticated,
            algorithm,
            der::tlv(der::OCTET_STRING, signature),
        ];
        if !unauthenticated.is_empty() {
            signer_info.push(der::set_of(der::context(1), unauthenticated));
        }
        let signer_info = der::constructed(
            der::SEQUENCE,
            &signer_info.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        );
        let signed_data = der::sequence(&[
            &der::small_integer(1),
            &der::tlv(der::SET, &der::algorithm_with_null(oid::SHA256)),
            &der::sequence(&[
                &der::oid(oid::SPC_INDIRECT_DATA),
                &der::tlv(der::context(0), &self.indirect_data),
            ]),
            &der::set_of(der::context(0), certificates.to_vec()),
            &der::tlv(der::SET, &signer_info),
        ]);
        der::sequence(&[
            &der::oid(oid::SIGNED_DATA),
            &der::tlv(der::context(0), &signed_data),
        ])
    }
}

/// The SignerInfo's signature algorithm for a signer's key.
fn signature_algorithm(key: PublicKey<'_>) -> &'static [u8] {
    match key {
        PublicKey::Rsa(_) => oid::RSA_ENCRYPTION,
        _ => oid::ECDSA_WITH_SHA256,
    }
}
