//! Test fixtures made at test time: a minimal PE file, a code signing
//! certificate from a throwaway CA, and a stand-in timestamp authority
//! whose certificates a throwaway root issues ([`timestamp_root`]).
//! Nothing here is for production use.
use std::sync::LazyLock;
use std::time::SystemTime;

use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SerialNumber, date_time_ymd,
};
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair,
};
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::der::{self, Reader};
use crate::x509::Certificate;
use crate::{Statement, ToBeSigned, embed, image_digest, oid, time, timestamp};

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
            &[timestamp_root()],
        )
        .unwrap();
        let signed_data = to_be_signed
            .finish(&self.certificates, &signature, Some(&token.der))
            .unwrap();
        embed(unsigned, &signed_data).unwrap()
    }
}

/// A timestamp authority's answer to the TimeStampReq `request`: a granted
/// timestamp of now, signed by a throwaway authority whose certificate
/// [`timestamp_root`] issued.
pub fn timestamp_response(request: &[u8]) -> Vec<u8> {
    timestamp_response_with(request, &Stamp::default())
}

/// The root certificate, DER, that issues the stand-in authority's
/// certificates: made once per process, for tests to trust for timestamps.
pub fn timestamp_root() -> Vec<u8> {
    TIMESTAMP_ROOT.certificate.clone()
}

const TIMESTAMP_ROOT_NAME: &str = "MeshRMM test timestamp root";

static TIMESTAMP_ROOT: LazyLock<Authority> = LazyLock::new(|| Authority::root(TIMESTAMP_ROOT_NAME));

/// A certificate authority made at test time: its certificate, and what
/// issues certificates with its key.
struct Authority {
    certificate: Vec<u8>,
    issuer: Issuer<'static, KeyPair>,
}

impl Authority {
    /// A self-signed root named `name`.
    fn root(name: &str) -> Self {
        let params = authority_params(name);
        let key = KeyPair::generate().unwrap();
        let certificate = params.self_signed(&key).unwrap().der().to_vec();
        Self {
            certificate,
            issuer: Issuer::new(params, key),
        }
    }

    /// An authority with `params` and a P-384 key, which `parent` issues.
    fn issued(params: CertificateParams, parent: &Authority) -> Self {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let certificate = params
            .signed_by(&key, &parent.issuer)
            .unwrap()
            .der()
            .to_vec();
        Self {
            certificate,
            issuer: Issuer::new(params, key),
        }
    }
}

/// A certificate authority's certificate parameters, naming it `name`.
fn authority_params(name: &str) -> CertificateParams {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

/// What the stand-in authority's certificate says it may sign.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usage {
    /// Time stamping, critical, as RFC 3161 has it.
    TimeStamping,
    /// Time stamping, not critical.
    NotCritical,
    /// Code signing, critical.
    CodeSigning,
    /// Nothing said: any purpose.
    None,
}

/// How the stand-in authority's certificate chains to a root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chain {
    /// [`timestamp_root`] issued it.
    Root,
    /// A time-stamping certificate authority with a P-384 key issued it, and
    /// [`timestamp_root`] issued that authority's certificate, which the
    /// token includes.
    Intermediate,
    /// As [`Chain::Intermediate`], but the token leaves out the
    /// intermediate authority's certificate.
    MissingIntermediate,
    /// Another root issued it, whose certificate the token includes.
    OtherRoot,
    /// A root named as [`timestamp_root`] is, with another key, issued it; the
    /// token includes that root's certificate.
    ForgedRoot,
    /// As [`Chain::Intermediate`], but the intermediate's certificate says
    /// it's no certificate authority.
    NotAuthority,
    /// As [`Chain::Intermediate`], but the intermediate's key usage doesn't
    /// allow signing certificates.
    NoCertificateSigning,
    /// As [`Chain::Intermediate`], but the intermediate's extended key usage
    /// is code signing only.
    CodeSigningIntermediate,
    /// As [`Chain::Intermediate`], but the intermediate's certificate was
    /// valid only in 2001.
    ExpiredIntermediate,
    /// This many time-stamping certificate authorities in a row:
    /// [`timestamp_root`] issued the first's certificate, each issued the
    /// next's, and the last issued the authority's. The token includes them
    /// all.
    Intermediates(usize),
    /// As [`Chain::Intermediates`] with two, but the first's certificate
    /// allows no certificate authority below it (`pathLenConstraint` 0).
    LimitedIntermediate,
    /// Two certificate authorities that issued each other's certificates, one
    /// of which issued the authority's. Neither is [`timestamp_root`]'s, and
    /// the token includes both.
    Cycle,
    /// This many certificate authorities' certificates named as
    /// [`timestamp_root`] is, with one key that isn't the root's, so that each
    /// issued every other and the authority's. The token includes them all:
    /// what anyone between a server and its time-stamping service could send
    /// to make the chain as slow as possible to check.
    SameNameAuthorities(usize),
}

/// When the stand-in authority's certificate is valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Validity {
    /// From 1975 to 4096.
    Always,
    /// Only in 2001.
    Expired,
    /// From 2100.
    NotYet,
}

/// The ESS signing certificate attributes the authority signs, which name
/// its certificate by its hash (RFC 3161 and RFC 5816).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Named {
    /// SigningCertificateV2, with the SHA-256 hash it has by default.
    V2,
    /// SigningCertificateV2 with a SHA-512 hash, which it names.
    V2Sha512,
    /// SigningCertificate, with a SHA-1 hash.
    V1,
    /// Both, as DigiCert's service signs.
    Both,
    /// Neither.
    Neither,
    /// SigningCertificateV2 naming another certificate.
    Other,
    /// SigningCertificateV2 naming the authority's certificate, and
    /// SigningCertificate another.
    OtherV1,
}

/// The authority's key, and the hash it signs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    P256Sha256,
    P384Sha384,
}

/// How the stand-in authority answers, for tests of what a token must be.
#[derive(Clone, Debug)]
pub struct Stamp {
    /// The time it stamps, as a GeneralizedTime.
    pub time: String,
    pub usage: Usage,
    pub validity: Validity,
    pub chain: Chain,
    pub named: Named,
    pub algorithm: Algorithm,
    /// A token nobody signed: no signer and no certificates.
    pub unsigned: bool,
    /// Signed with a key other than its certificate's.
    pub other_key: bool,
    /// Whether the token includes the authority's certificate.
    pub certificate: bool,
    /// The TSTInfo changed after the authority signed it.
    pub changed_after_signing: bool,
    /// What the signed contentType attribute names.
    pub content_type_attribute: &'static [u8],
    /// What the token says it holds.
    pub content_type: &'static [u8],
    /// A second signer besides the authority.
    pub second_signer: bool,
}

impl Default for Stamp {
    fn default() -> Self {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self {
            time: time::generalized(i64::try_from(now).unwrap()),
            usage: Usage::TimeStamping,
            validity: Validity::Always,
            chain: Chain::Root,
            named: Named::V2,
            algorithm: Algorithm::P256Sha256,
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
pub fn timestamp_response_with(request: &[u8], stamp: &Stamp) -> Vec<u8> {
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

    let (key_algorithm, signing_algorithm, digest_algorithm, signature_algorithm) =
        match stamp.algorithm {
            Algorithm::P256Sha256 => (
                &rcgen::PKCS_ECDSA_P256_SHA256,
                &ECDSA_P256_SHA256_ASN1_SIGNING,
                oid::SHA256,
                oid::ECDSA_WITH_SHA256,
            ),
            Algorithm::P384Sha384 => (
                &rcgen::PKCS_ECDSA_P384_SHA384,
                &ECDSA_P384_SHA384_ASN1_SIGNING,
                oid::SHA384,
                oid::ECDSA_WITH_SHA384,
            ),
        };
    let key = KeyPair::generate_for(key_algorithm).unwrap();
    let (authority, chain) = timestamp_authority(stamp, &key);
    let parsed = Certificate::parse(&authority).unwrap();
    let digest = match stamp.algorithm {
        Algorithm::P256Sha256 => Sha256::digest(&signed).to_vec(),
        Algorithm::P384Sha384 => Sha384::digest(&signed).to_vec(),
    };

    let attribute =
        |kind: &[u8], value: &[u8]| der::sequence(&[&der::oid(kind), &der::tlv(der::SET, value)]);
    // ESSCertID(v2) { [hashAlgorithm,] certHash, issuerSerial { issuer GeneralNames, serial } }
    let issuer_serial = der::sequence(&[
        &der::sequence(&[&der::tlv(der::context(4), parsed.issuer)]),
        &der::tlv(der::INTEGER, parsed.serial),
    ]);
    let names = |kind: &[u8], id: &[&[u8]]| {
        attribute(
            kind,
            &der::sequence(&[&der::sequence(&[&der::sequence(id)])]),
        )
    };
    let v2 = |certificate: &[u8]| {
        names(
            oid::SIGNING_CERTIFICATE_V2,
            &[
                &der::tlv(der::OCTET_STRING, &Sha256::digest(certificate)),
                &issuer_serial,
            ],
        )
    };
    let v1 = |certificate: &[u8]| {
        let sha1 = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, certificate);
        names(
            oid::SIGNING_CERTIFICATE,
            &[&der::tlv(der::OCTET_STRING, sha1.as_ref()), &issuer_serial],
        )
    };
    let other = timestamp_root();
    let mut attributes = vec![
        attribute(oid::CONTENT_TYPE, &der::oid(stamp.content_type_attribute)),
        attribute(oid::MESSAGE_DIGEST, &der::tlv(der::OCTET_STRING, &digest)),
    ];
    match stamp.named {
        Named::V2 => attributes.push(v2(&authority)),
        Named::V2Sha512 => attributes.push(names(
            oid::SIGNING_CERTIFICATE_V2,
            &[
                &der::algorithm_with_null(oid::SHA512),
                &der::tlv(der::OCTET_STRING, &Sha512::digest(&authority)),
                &issuer_serial,
            ],
        )),
        Named::V1 => attributes.push(v1(&authority)),
        Named::Both => attributes.extend([v2(&authority), v1(&authority)]),
        Named::Neither => {}
        Named::Other => attributes.push(v2(&other)),
        Named::OtherV1 => attributes.extend([v2(&authority), v1(&other)]),
    }
    let attributes = der::set_of(der::SET, attributes);

    let signing_key = if stamp.other_key {
        KeyPair::generate_for(key_algorithm).unwrap()
    } else {
        key
    };
    let signing_key = EcdsaKeyPair::from_pkcs8(
        signing_algorithm,
        &signing_key.serialize_der(),
        &SystemRandom::new(),
    )
    .unwrap();
    let signature = signing_key.sign(&SystemRandom::new(), &attributes).unwrap();
    let mut authenticated = attributes.clone();
    authenticated[0] = der::context(0);
    let signer_info = der::sequence(&[
        &der::small_integer(1),
        &der::sequence(&[parsed.issuer, &der::tlv(der::INTEGER, parsed.serial)]),
        &der::algorithm_with_null(digest_algorithm),
        &authenticated,
        &der::algorithm_without_parameters(signature_algorithm),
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
        der::tlv(der::SET, &der::algorithm_with_null(digest_algorithm)),
        der::sequence(&[
            &der::oid(stamp.content_type),
            &der::tlv(der::context(0), &der::tlv(der::OCTET_STRING, &carried)),
        ]),
    ];
    if !stamp.unsigned {
        let mut certificates = chain;
        if stamp.certificate {
            certificates.insert(0, authority);
        }
        if !certificates.is_empty() {
            signed_data.push(der::tlv(der::context(0), &certificates.concat()));
        }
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

/// The stand-in authority's certificate for `key`, issued as `stamp.chain`
/// has it and saying it may sign `stamp.usage`, and the other certificates
/// the token includes.
fn timestamp_authority(stamp: &Stamp, key: &KeyPair) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "MeshRMM test timestamps");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let critical = |purpose: &[u8]| {
        let mut extension = CustomExtension::from_oid_content(
            &[2, 5, 29, 37],
            der::sequence(&[&der::oid(purpose)]),
        );
        extension.set_criticality(true);
        extension
    };
    match stamp.usage {
        Usage::TimeStamping => params.custom_extensions.push(critical(oid::TIME_STAMPING)),
        Usage::NotCritical => {
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::TimeStamping];
        }
        Usage::CodeSigning => params.custom_extensions.push(critical(oid::CODE_SIGNING)),
        Usage::None => {}
    }
    match stamp.validity {
        Validity::Always => {}
        Validity::Expired => in_2001(&mut params),
        Validity::NotYet => {
            params.not_before = date_time_ymd(2100, 1, 1);
            params.not_after = date_time_ymd(2101, 1, 1);
        }
    }

    let root = &*TIMESTAMP_ROOT;
    let issue = |issuer: &Authority| {
        params
            .signed_by(key, &issuer.issuer)
            .unwrap()
            .der()
            .to_vec()
    };
    let intermediate = |change: fn(&mut CertificateParams)| {
        let mut params = time_stamping_authority_params("MeshRMM test timestamp CA");
        change(&mut params);
        Authority::issued(params, root)
    };
    match stamp.chain {
        Chain::Root => (issue(root), Vec::new()),
        Chain::OtherRoot | Chain::ForgedRoot => {
            let other = Authority::root(if stamp.chain == Chain::ForgedRoot {
                TIMESTAMP_ROOT_NAME
            } else {
                "Someone else's timestamp root"
            });
            (issue(&other), vec![other.certificate])
        }
        Chain::Intermediate
        | Chain::MissingIntermediate
        | Chain::NotAuthority
        | Chain::NoCertificateSigning
        | Chain::CodeSigningIntermediate
        | Chain::ExpiredIntermediate => {
            let ca = intermediate(match stamp.chain {
                Chain::NotAuthority => |params| params.is_ca = IsCa::ExplicitNoCa,
                Chain::NoCertificateSigning => {
                    |params| params.key_usages = vec![KeyUsagePurpose::DigitalSignature]
                }
                Chain::CodeSigningIntermediate => {
                    |params| params.extended_key_usages = vec![ExtendedKeyUsagePurpose::CodeSigning]
                }
                Chain::ExpiredIntermediate => in_2001,
                _ => |_| {},
            });
            let included = if stamp.chain == Chain::MissingIntermediate {
                Vec::new()
            } else {
                vec![ca.certificate.clone()]
            };
            (issue(&ca), included)
        }
        Chain::Intermediates(count) => {
            let mut issued: Vec<Authority> = Vec::new();
            for number in 1..=count {
                let params =
                    time_stamping_authority_params(&format!("MeshRMM test timestamp CA {number}"));
                let next = Authority::issued(params, issued.last().unwrap_or(root));
                issued.push(next);
            }
            let included = issued.iter().map(|ca| ca.certificate.clone()).collect();
            (issue(issued.last().unwrap_or(root)), included)
        }
        Chain::LimitedIntermediate => {
            let mut params = time_stamping_authority_params("MeshRMM test timestamp CA 1");
            params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
            let first = Authority::issued(params, root);
            let params = time_stamping_authority_params("MeshRMM test timestamp CA 2");
            let second = Authority::issued(params, &first);
            let included = vec![first.certificate.clone(), second.certificate.clone()];
            (issue(&second), included)
        }
        Chain::Cycle => {
            let (first, second) = (
                time_stamping_authority_params("MeshRMM test timestamp CA A"),
                time_stamping_authority_params("MeshRMM test timestamp CA B"),
            );
            let (first_key, second_key) =
                (KeyPair::generate().unwrap(), KeyPair::generate().unwrap());
            let (by_first, by_second) = (
                Issuer::from_params(&first, &first_key),
                Issuer::from_params(&second, &second_key),
            );
            let certificate =
                |params: &CertificateParams, key: &KeyPair, issuer: &Issuer<'_, &KeyPair>| {
                    params.signed_by(key, issuer).unwrap().der().to_vec()
                };
            let included = vec![
                certificate(&first, &first_key, &by_second),
                certificate(&second, &second_key, &by_first),
            ];
            (certificate(&params, key, &by_first), included)
        }
        Chain::SameNameAuthorities(count) => {
            let copies_key = KeyPair::generate().unwrap();
            let included = (1..=count)
                .map(|serial| {
                    let mut params = authority_params(TIMESTAMP_ROOT_NAME);
                    params.serial_number = Some(SerialNumber::from(serial as u64));
                    params.self_signed(&copies_key).unwrap().der().to_vec()
                })
                .collect();
            let copy = authority_params(TIMESTAMP_ROOT_NAME);
            let authority = params
                .signed_by(key, &Issuer::from_params(&copy, &copies_key))
                .unwrap()
                .der()
                .to_vec();
            (authority, included)
        }
    }
}

/// The parameters of a certificate authority named `name` that may issue
/// time-stamping authorities' certificates.
fn time_stamping_authority_params(name: &str) -> CertificateParams {
    let mut params = authority_params(name);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::TimeStamping];
    params
}

/// Makes `params` a certificate valid only in 2001.
fn in_2001(params: &mut CertificateParams) {
    params.not_before = date_time_ymd(2001, 1, 1);
    params.not_after = date_time_ymd(2001, 12, 31);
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
