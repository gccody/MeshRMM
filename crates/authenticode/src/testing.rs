//! Test fixtures made at test time: a minimal PE file, a code signing
//! certificate from a throwaway CA, and a stand-in timestamp authority.
//! Nothing here is for production use.
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use sha2::{Digest, Sha256};

use crate::der::{self, Reader};
use crate::x509::Certificate;
use crate::{Statement, ToBeSigned, embed, image_digest, oid, timestamp};

/// The time [`timestamp_response`] stamps.
pub const TIMESTAMP_TIME: &str = "20261217120000Z";

/// A minimal PE32+ file: its headers, then one section holding `code`.
pub fn pe(code: &[u8]) -> Vec<u8> {
    let mut file = vec![0_u8; 0x200];
    file[..2].copy_from_slice(b"MZ");
    file[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    file[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    file[coff..coff + 2].copy_from_slice(&0x8664_u16.to_le_bytes());
    file[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
    file[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
    let optional = coff + 20;
    file[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    file[optional + 60..optional + 64].copy_from_slice(&0x200_u32.to_le_bytes());
    file[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
    let section = optional + 240;
    file[section..section + 5].copy_from_slice(b".text");
    let raw_size = code.len().next_multiple_of(0x200).max(0x200) as u32;
    file[section + 16..section + 20].copy_from_slice(&raw_size.to_le_bytes());
    file[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
    file.extend_from_slice(code);
    file.resize(0x200 + raw_size as usize, 0xcc);
    file
}

/// A code signing certificate issued by a throwaway CA, and its P-256 key.
pub struct TestSigner {
    certificates: Vec<Vec<u8>>,
    key: EcdsaKeyPair,
    /// The CA's certificate, which tests may trust.
    pub ca: Vec<u8>,
}

impl TestSigner {
    pub fn new(subject: &str) -> Self {
        Self::make(subject, true)
    }

    /// A certificate that doesn't allow code signing.
    pub fn without_code_signing(subject: &str) -> Self {
        Self::make(subject, false)
    }

    fn make(subject: &str, code_signing: bool) -> Self {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.distinguished_name = DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "MeshRMM test CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_key = KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap().der().to_vec();
        let issuer = Issuer::new(ca_params, ca_key);

        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, subject);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = if code_signing {
            vec![ExtendedKeyUsagePurpose::CodeSigning]
        } else {
            vec![ExtendedKeyUsagePurpose::ClientAuth]
        };
        let key = KeyPair::generate().unwrap();
        let leaf = params.signed_by(&key, &issuer).unwrap().der().to_vec();
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_ASN1_SIGNING,
            &key.serialize_der(),
            &SystemRandom::new(),
        )
        .unwrap();
        Self {
            certificates: vec![leaf, ca.clone()],
            key,
            ca,
        }
    }

    /// The chain: the signer's certificate, then the CA's.
    pub fn certificates(&self) -> &[Vec<u8>] {
        &self.certificates
    }

    /// This key's signature of `message`.
    pub fn signature(&self, message: &[u8]) -> Vec<u8> {
        self.key
            .sign(&SystemRandom::new(), message)
            .unwrap()
            .as_ref()
            .to_vec()
    }

    /// `unsigned`, signed and timestamped by [`timestamp_response`].
    pub fn sign(&self, unsigned: &[u8], statement: &Statement<'_>) -> Vec<u8> {
        let to_be_signed = ToBeSigned::new(&image_digest(unsigned).unwrap(), statement);
        let signature = self.signature(to_be_signed.message());
        let nonce = 0x1234_5678;
        let token = timestamp::token(
            &timestamp_response(&timestamp::request(&signature, nonce)),
            &signature,
            nonce,
        )
        .unwrap();
        let signed_data = to_be_signed
            .finish(&self.certificates, &signature, Some(&token.der))
            .unwrap();
        embed(unsigned, &signed_data).unwrap()
    }
}

/// A timestamp authority's answer to the TimeStampReq `request`: a granted
/// timestamp at [`TIMESTAMP_TIME`], signed by a throwaway authority.
pub fn timestamp_response(request: &[u8]) -> Vec<u8> {
    let mut fields = der::single(request)
        .unwrap()
        .expect_tag(der::SEQUENCE)
        .unwrap()
        .contents();
    fields.small_integer().unwrap();
    let imprint = fields.expect(der::SEQUENCE).unwrap().raw;
    fields.optional(der::OID).unwrap();
    let nonce = fields
        .optional(der::INTEGER)
        .unwrap()
        .map(|nonce| nonce.raw);

    let mut tst_info = vec![
        der::small_integer(1),
        der::oid(&[0x2a, 0x03, 0x04]), // policy 1.2.3.4
        imprint.to_vec(),
        der::small_integer(1),
        der::tlv(der::GENERALIZED_TIME, TIMESTAMP_TIME.as_bytes()),
    ];
    tst_info.extend(nonce.map(<[u8]>::to_vec));
    let tst_info = der::constructed(
        der::SEQUENCE,
        &tst_info.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    );

    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "MeshRMM test timestamps");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::TimeStamping];
    let authority_key = KeyPair::generate().unwrap();
    let authority = params.self_signed(&authority_key).unwrap().der().to_vec();
    let authority_certificate = Certificate::parse(&authority).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_ASN1_SIGNING,
        &authority_key.serialize_der(),
        &SystemRandom::new(),
    )
    .unwrap();
    let attribute =
        |kind: &[u8], value: &[u8]| der::sequence(&[&der::oid(kind), &der::tlv(der::SET, value)]);
    let attributes = der::set_of(
        der::SET,
        vec![
            attribute(oid::CONTENT_TYPE, &der::oid(oid::TST_INFO)),
            attribute(
                oid::MESSAGE_DIGEST,
                &der::tlv(der::OCTET_STRING, &Sha256::digest(&tst_info)),
            ),
        ],
    );
    let signature = key.sign(&SystemRandom::new(), &attributes).unwrap();
    let mut authenticated = attributes.clone();
    authenticated[0] = der::context(0);
    let signer_info = der::sequence(&[
        &der::small_integer(1),
        &der::sequence(&[
            authority_certificate.issuer,
            &der::tlv(der::INTEGER, authority_certificate.serial),
        ]),
        &der::algorithm_with_null(oid::SHA256),
        &authenticated,
        &der::algorithm_without_parameters(oid::ECDSA_WITH_SHA256),
        &der::tlv(der::OCTET_STRING, signature.as_ref()),
    ]);
    let signed_data = der::sequence(&[
        &der::small_integer(3),
        &der::tlv(der::SET, &der::algorithm_with_null(oid::SHA256)),
        &der::sequence(&[
            &der::oid(oid::TST_INFO),
            &der::tlv(der::context(0), &der::tlv(der::OCTET_STRING, &tst_info)),
        ]),
        &der::tlv(der::context(0), &authority),
        &der::tlv(der::SET, &signer_info),
    ]);
    let token = der::sequence(&[
        &der::oid(oid::SIGNED_DATA),
        &der::tlv(der::context(0), &signed_data),
    ]);
    der::sequence(&[&der::sequence(&[&der::small_integer(0)]), &token])
}

/// The nonce in the TimeStampReq `request`, for a stand-in authority that
/// answers it with something else.
pub fn timestamp_nonce(request: &[u8]) -> Option<u64> {
    let mut fields = der::single(request).ok()?.contents();
    fields.small_integer().ok()?;
    fields.expect(der::SEQUENCE).ok()?;
    fields.optional(der::OID).ok()?;
    let nonce = fields.optional(der::INTEGER).ok()??;
    Reader::new(nonce.raw, 0).small_integer().ok()
}
