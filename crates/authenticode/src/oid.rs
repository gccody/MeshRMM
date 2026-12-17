//! The object identifiers an Authenticode signature uses, as the contents of
//! their DER encodings.

/// 1.2.840.113549.1.7.2, PKCS #7 signedData.
pub(crate) const SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
/// 1.3.6.1.4.1.311.2.1.4, SPC_INDIRECT_DATA_OBJID: what an Authenticode
/// signature signs.
pub(crate) const SPC_INDIRECT_DATA: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x04];
/// 1.3.6.1.4.1.311.2.1.15, SPC_PE_IMAGE_DATAOBJ.
pub(crate) const SPC_PE_IMAGE_DATA: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0f];
/// 1.3.6.1.4.1.311.2.1.12, SPC_SP_OPUS_INFO_OBJID: the program's name.
pub(crate) const SPC_SP_OPUS_INFO: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0c];
/// 1.3.6.1.4.1.311.2.1.11, SPC_STATEMENT_TYPE_OBJID.
pub(crate) const SPC_STATEMENT_TYPE: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0b];
/// 1.3.6.1.4.1.311.2.1.21, SPC_INDIVIDUAL_SP_KEY_PURPOSE_OBJID.
pub(crate) const SPC_INDIVIDUAL_CODE_SIGNING: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x15];
/// 1.3.6.1.4.1.311.3.3.1, szOID_RFC3161_counterSign: an RFC 3161
/// timestamp, as an unauthenticated attribute.
pub(crate) const RFC3161_TIMESTAMP: &[u8] =
    &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x03, 0x03, 0x01];
/// 1.2.840.113549.1.9.3, the contentType attribute.
pub(crate) const CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
/// 1.2.840.113549.1.9.4, the messageDigest attribute.
pub(crate) const MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
/// 1.2.840.113549.1.9.16.1.4, id-ct-TSTInfo: what a timestamp signs.
pub(crate) const TST_INFO: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x10, 0x01, 0x04,
];
/// 2.16.840.1.101.3.4.2.1, SHA-256.
pub(crate) const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
/// 1.2.840.113549.1.1.1, rsaEncryption.
pub(crate) const RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
/// 1.2.840.113549.1.1.11, sha256WithRSAEncryption.
pub(crate) const SHA256_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
/// 1.2.840.10045.2.1, id-ecPublicKey.
pub(crate) const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// 1.2.840.10045.4.3.2, ecdsa-with-SHA256.
pub(crate) const ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// 1.2.840.10045.3.1.7, the P-256 curve.
pub(crate) const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// 1.3.132.0.34, the P-384 curve.
pub(crate) const P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
/// 2.5.29.37, the extended key usage extension.
pub(crate) const EXTENDED_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
/// 1.3.6.1.5.5.7.3.3, code signing.
pub(crate) const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
/// 2.5.4.3, commonName.
pub(crate) const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
/// 2.5.4.10, organizationName.
pub(crate) const ORGANIZATION: &[u8] = &[0x55, 0x04, 0x0a];

/// 2.25.66546675986371066789241915066413565424.1: the authenticated
/// attribute holding the origin of the server that signed a MeshRMM build.
/// (2.25 is the arc for UUIDs; this one's is
/// 32106c70-edce-46b3-88e0-be3f8ed945f0.)
pub(crate) const MESHRMM_ORIGIN: &[u8] = &[
    0x69, 0xe4, 0x90, 0xb6, 0x9c, 0x9d, 0xdc, 0xf2, 0x9a, 0xe7, 0x88, 0xf0, 0xaf, 0xc7, 0xf8, 0xf6,
    0xe5, 0x8b, 0x70, 0x01,
];
/// 2.25.66546675986371066789241915066413565424.2: the unauthenticated
/// attribute holding a signed Agent's enrollment slot.
pub(crate) const MESHRMM_ENROLLMENT: &[u8] = &[
    0x69, 0xe4, 0x90, 0xb6, 0x9c, 0x9d, 0xdc, 0xf2, 0x9a, 0xe7, 0x88, 0xf0, 0xaf, 0xc7, 0xf8, 0xf6,
    0xe5, 0x8b, 0x70, 0x02,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The DER contents of the OID written `dotted`.
    fn encode(dotted: &str) -> Vec<u8> {
        fn arc(out: &mut Vec<u8>, mut value: u128) {
            let mut bytes = vec![(value & 0x7f) as u8];
            value >>= 7;
            while value > 0 {
                bytes.push(0x80 | (value & 0x7f) as u8);
                value >>= 7;
            }
            out.extend(bytes.iter().rev());
        }
        let arcs: Vec<u128> = dotted.split('.').map(|arc| arc.parse().unwrap()).collect();
        let mut out = Vec::new();
        arc(&mut out, arcs[0] * 40 + arcs[1]);
        for &value in &arcs[2..] {
            arc(&mut out, value);
        }
        out
    }

    #[test]
    fn match_their_dotted_forms() {
        for (oid, dotted) in [
            (SIGNED_DATA, "1.2.840.113549.1.7.2"),
            (SPC_INDIRECT_DATA, "1.3.6.1.4.1.311.2.1.4"),
            (SPC_PE_IMAGE_DATA, "1.3.6.1.4.1.311.2.1.15"),
            (SPC_SP_OPUS_INFO, "1.3.6.1.4.1.311.2.1.12"),
            (SPC_STATEMENT_TYPE, "1.3.6.1.4.1.311.2.1.11"),
            (SPC_INDIVIDUAL_CODE_SIGNING, "1.3.6.1.4.1.311.2.1.21"),
            (RFC3161_TIMESTAMP, "1.3.6.1.4.1.311.3.3.1"),
            (CONTENT_TYPE, "1.2.840.113549.1.9.3"),
            (MESSAGE_DIGEST, "1.2.840.113549.1.9.4"),
            (TST_INFO, "1.2.840.113549.1.9.16.1.4"),
            (SHA256, "2.16.840.1.101.3.4.2.1"),
            (RSA_ENCRYPTION, "1.2.840.113549.1.1.1"),
            (SHA256_WITH_RSA, "1.2.840.113549.1.1.11"),
            (EC_PUBLIC_KEY, "1.2.840.10045.2.1"),
            (ECDSA_WITH_SHA256, "1.2.840.10045.4.3.2"),
            (P256, "1.2.840.10045.3.1.7"),
            (P384, "1.3.132.0.34"),
            (EXTENDED_KEY_USAGE, "2.5.29.37"),
            (CODE_SIGNING, "1.3.6.1.5.5.7.3.3"),
            (COMMON_NAME, "2.5.4.3"),
            (ORGANIZATION, "2.5.4.10"),
            (
                MESHRMM_ORIGIN,
                "2.25.66546675986371066789241915066413565424.1",
            ),
            (
                MESHRMM_ENROLLMENT,
                "2.25.66546675986371066789241915066413565424.2",
            ),
        ] {
            assert_eq!(oid, encode(dotted), "{dotted}");
        }
    }
}
