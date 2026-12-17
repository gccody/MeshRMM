//! Test fixtures made at test time: a minimal PE file, a code signing
//! certificate from a throwaway CA, and a stand-in timestamp authority.
//! Nothing here is for production use.
use std::time::SystemTime;

use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use sha2::{Digest, Sha256};

use crate::der::{self, Reader};
use crate::x509::Certificate;
use crate::{Statement, ToBeSigned, embed, image_digest, oid, timestamp};

/// A minimal PE32+ executable: its headers, then one section holding `code`.
/// Windows reads it as an image, though it doesn't run.
pub fn pe(code: &[u8]) -> Vec<u8> {
    let mut file = vec![0_u8; 0x200];
    let mut put =
        |offset: usize, bytes: &[u8]| file[offset..offset + bytes.len()].copy_from_slice(bytes);
    put(0, b"MZ");
    put(0x3c, &0x80_u32.to_le_bytes());
    put(0x80, b"PE\0\0");
    let coff = 0x84;
    put(coff, &0x8664_u16.to_le_bytes()); // AMD64
    put(coff + 2, &1_u16.to_le_bytes()); // one section
    put(coff + 16, &240_u16.to_le_bytes()); // SizeOfOptionalHeader
    put(coff + 18, &0x22_u16.to_le_bytes()); // an executable, large-address-aware image
    let optional = coff + 20;
    let raw_size = code.len().next_multiple_of(0x200).max(0x200) as u32;
    let virtual_size = raw_size.next_multiple_of(0x1000);
    put(optional, &0x20b_u16.to_le_bytes()); // PE32+
    put(optional + 4, &raw_size.to_le_bytes()); // SizeOfCode
    put(optional + 16, &0x1000_u32.to_le_bytes()); // AddressOfEntryPoint
    put(optional + 20, &0x1000_u32.to_le_bytes()); // BaseOfCode
    put(optional + 24, &0x1_4000_0000_u64.to_le_bytes()); // ImageBase
    put(optional + 32, &0x1000_u32.to_le_bytes()); // SectionAlignment
    put(optional + 36, &0x200_u32.to_le_bytes()); // FileAlignment
    put(optional + 40, &6_u16.to_le_bytes()); // MajorOperatingSystemVersion
    put(optional + 48, &6_u16.to_le_bytes()); // MajorSubsystemVersion
    put(optional + 56, &(0x1000 + virtual_size).to_le_bytes()); // SizeOfImage
    put(optional + 60, &0x200_u32.to_le_bytes()); // SizeOfHeaders
    put(optional + 68, &3_u16.to_le_bytes()); // the console subsystem
    put(optional + 70, &0x8160_u16.to_le_bytes()); // DllCharacteristics
    put(optional + 72, &0x10_0000_u64.to_le_bytes()); // SizeOfStackReserve
    put(optional + 80, &0x1000_u64.to_le_bytes()); // SizeOfStackCommit
    put(optional + 88, &0x10_0000_u64.to_le_bytes()); // SizeOfHeapReserve
    put(optional + 96, &0x1000_u64.to_le_bytes()); // SizeOfHeapCommit
    put(optional + 108, &16_u32.to_le_bytes()); // NumberOfRvaAndSizes
    let section = optional + 240;
    put(section, b".text");
    put(section + 8, &raw_size.to_le_bytes()); // VirtualSize
    put(section + 12, &0x1000_u32.to_le_bytes()); // VirtualAddress
    put(section + 16, &raw_size.to_le_bytes()); // SizeOfRawData
    put(section + 20, &0x200_u32.to_le_bytes()); // PointerToRawData
    put(section + 36, &0x6000_0020_u32.to_le_bytes()); // code, executable, readable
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
        Self::make(subject, Some(ExtendedKeyUsagePurpose::CodeSigning))
    }

    /// A certificate that doesn't allow code signing.
    pub fn without_code_signing(subject: &str) -> Self {
        Self::make(subject, Some(ExtendedKeyUsagePurpose::ClientAuth))
    }

    /// A certificate that names no extended key usage, so allows any.
    pub fn without_extended_key_usage(subject: &str) -> Self {
        Self::make(subject, None)
    }

    fn make(subject: &str, usage: Option<ExtendedKeyUsagePurpose>) -> Self {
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
        params.extended_key_usages = usage.into_iter().collect();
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
            SystemTime::now(),
        )
        .unwrap();
        let signed_data = to_be_signed
            .finish(&self.certificates, &signature, Some(&token.der))
            .unwrap();
        embed(unsigned, &signed_data).unwrap()
    }
}

/// A timestamp authority's answer to the TimeStampReq `request`: a granted
/// timestamp of now, signed by a throwaway authority.
pub fn timestamp_response(request: &[u8]) -> Vec<u8> {
    timestamp_response_with(request, &Stamp::default())
}

/// What the stand-in authority's certificate says it may sign.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Usage {
    /// Time stamping, critical, as RFC 3161 has it.
    TimeStamping,
    /// Time stamping, not critical.
    NotCritical,
    /// Code signing, critical.
    CodeSigning,
    /// Nothing said: any purpose.
    None,
}

/// How the stand-in authority answers, for tests of what a token must be.
#[derive(Clone, Debug)]
pub(crate) struct Stamp {
    /// The time it stamps, as a GeneralizedTime.
    pub(crate) time: String,
    pub(crate) usage: Usage,
    /// A token nobody signed: no signer and no certificates.
    pub(crate) unsigned: bool,
    /// Signed with a key other than its certificate's.
    pub(crate) other_key: bool,
    /// Whether the token includes the authority's certificate.
    pub(crate) certificate: bool,
    /// The TSTInfo changed after the authority signed it.
    pub(crate) changed_after_signing: bool,
    /// What the signed contentType attribute names.
    pub(crate) content_type_attribute: &'static [u8],
    /// What the token says it holds.
    pub(crate) content_type: &'static [u8],
    /// A second signer besides the authority.
    pub(crate) second_signer: bool,
}

impl Default for Stamp {
    fn default() -> Self {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self {
            time: timestamp::generalized(i64::try_from(now).unwrap()),
            usage: Usage::TimeStamping,
            unsigned: false,
            other_key: false,
            certificate: true,
            changed_after_signing: false,
            content_type_attribute: oid::TST_INFO,
            content_type: oid::TST_INFO,
            second_signer: false,
        }
    }
}

/// The answer to `request` that `stamp` describes.
pub(crate) fn timestamp_response_with(request: &[u8], stamp: &Stamp) -> Vec<u8> {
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

    let tst_info = |serial: u64| {
        let mut fields = vec![
            der::small_integer(1),
            der::oid(&[0x2a, 0x03, 0x04]), // policy 1.2.3.4
            imprint.to_vec(),
            der::small_integer(serial),
            der::tlv(der::GENERALIZED_TIME, stamp.time.as_bytes()),
        ];
        fields.extend(nonce.map(<[u8]>::to_vec));
        der::constructed(
            der::SEQUENCE,
            &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        )
    };
    let signed = tst_info(1);
    let carried = if stamp.changed_after_signing {
        tst_info(2)
    } else {
        signed.clone()
    };

    let (authority, key) = timestamp_authority(stamp.usage);
    let attribute =
        |kind: &[u8], value: &[u8]| der::sequence(&[&der::oid(kind), &der::tlv(der::SET, value)]);
    let attributes = der::set_of(
        der::SET,
        vec![
            attribute(oid::CONTENT_TYPE, &der::oid(stamp.content_type_attribute)),
            attribute(
                oid::MESSAGE_DIGEST,
                &der::tlv(der::OCTET_STRING, &Sha256::digest(&signed)),
            ),
        ],
    );
    let signing_key = if stamp.other_key {
        timestamp_authority(stamp.usage).1
    } else {
        key
    };
    let signature = signing_key.sign(&SystemRandom::new(), &attributes).unwrap();
    let mut authenticated = attributes.clone();
    authenticated[0] = der::context(0);
    let parsed = Certificate::parse(&authority).unwrap();
    let signer_info = der::sequence(&[
        &der::small_integer(1),
        &der::sequence(&[parsed.issuer, &der::tlv(der::INTEGER, parsed.serial)]),
        &der::algorithm_with_null(oid::SHA256),
        &authenticated,
        &der::algorithm_without_parameters(oid::ECDSA_WITH_SHA256),
        &der::tlv(der::OCTET_STRING, signature.as_ref()),
    ]);
    let mut signer_infos = Vec::new();
    if !stamp.unsigned {
        signer_infos.push(signer_info.clone());
    }
    if stamp.second_signer {
        let mut second = signer_info;
        // Another signer's signature, which nothing checks before refusing two.
        let last = second.len() - 1;
        second[last] ^= 1;
        signer_infos.push(second);
    }
    let mut signed_data = vec![
        der::small_integer(3),
        der::tlv(der::SET, &der::algorithm_with_null(oid::SHA256)),
        der::sequence(&[
            &der::oid(stamp.content_type),
            &der::tlv(der::context(0), &der::tlv(der::OCTET_STRING, &carried)),
        ]),
    ];
    if stamp.certificate && !stamp.unsigned {
        signed_data.push(der::tlv(der::context(0), &authority));
    }
    signed_data.push(der::set_of(der::SET, signer_infos));
    let signed_data = der::constructed(
        der::SEQUENCE,
        &signed_data.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    );
    let token = der::sequence(&[
        &der::oid(oid::SIGNED_DATA),
        &der::tlv(der::context(0), &signed_data),
    ]);
    der::sequence(&[&der::sequence(&[&der::small_integer(0)]), &token])
}

/// A throwaway authority's certificate, saying it may sign `usage`, and its
/// key.
fn timestamp_authority(usage: Usage) -> (Vec<u8>, EcdsaKeyPair) {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "MeshRMM test timestamps");
    let critical = |purpose: &[u8]| {
        let mut extension = CustomExtension::from_oid_content(
            &[2, 5, 29, 37],
            der::sequence(&[&der::oid(purpose)]),
        );
        extension.set_criticality(true);
        extension
    };
    match usage {
        Usage::TimeStamping => params.custom_extensions.push(critical(oid::TIME_STAMPING)),
        Usage::NotCritical => {
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::TimeStamping];
        }
        Usage::CodeSigning => params.custom_extensions.push(critical(oid::CODE_SIGNING)),
        Usage::None => {}
    }
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap().der().to_vec();
    let key = EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_ASN1_SIGNING,
        &key.serialize_der(),
        &SystemRandom::new(),
    )
    .unwrap();
    (certificate, key)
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
