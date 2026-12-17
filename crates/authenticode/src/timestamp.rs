//! RFC 3161 timestamps of a signature, which keep it valid after its
//! certificate expires. Authenticode timestamps the signature value: the
//! request's message imprint is its SHA-256 digest.
//!
//! The server sends [`request`] to a timestamp authority (as
//! `application/timestamp-query`) and passes the answer to [`token`].
use sha2::{Digest, Sha256};

use crate::der::{self, Reader};
use crate::{Error, oid};

/// The media type of a request.
pub const REQUEST_TYPE: &str = "application/timestamp-query";
/// The media type of an answer.
pub const RESPONSE_TYPE: &str = "application/timestamp-reply";

/// A TimeStampReq for `signature`, with `nonce`, asking for the authority's
/// certificate.
pub fn request(signature: &[u8], nonce: u64) -> Vec<u8> {
    der::sequence(&[
        &der::small_integer(1),
        &message_imprint(signature),
        &der::small_integer(nonce),
        &[der::BOOLEAN, 1, 0xff],
    ])
}

fn message_imprint(signature: &[u8]) -> Vec<u8> {
    der::sequence(&[
        &der::algorithm_with_null(oid::SHA256),
        &der::tlv(der::OCTET_STRING, &Sha256::digest(signature)),
    ])
}

/// A timestamp token an authority granted.
#[derive(Clone, Debug)]
pub struct Token {
    /// The TimeStampToken, for [`crate::ToBeSigned::finish`].
    pub der: Vec<u8>,
    /// When the authority says the signature existed, as it wrote it
    /// (`YYYYMMDDhhmmss[.s]Z`).
    pub time: String,
}

/// The token in the TimeStampResp `response`, once it's checked to be a
/// granted timestamp of `signature` answering the request with `nonce`.
pub fn token(response: &[u8], signature: &[u8], nonce: u64) -> Result<Token, Error> {
    let not_der = |_| Error::Timestamp("the timestamp authority's answer is not DER".to_owned());
    let mut outer = Reader::new(response, 0);
    let mut fields = outer.expect(der::SEQUENCE).map_err(not_der)?.contents();
    outer.finish().map_err(not_der)?;
    let mut status = fields.expect(der::SEQUENCE).map_err(not_der)?.contents();
    let granted = status.small_integer().map_err(not_der)?;
    // 0 is granted, 1 granted with modifications.
    if granted > 1 {
        let text = status
            .optional(der::SEQUENCE)
            .ok()
            .flatten()
            .and_then(|texts| {
                let mut texts = texts.contents();
                texts.expect(der::UTF8_STRING).ok()
            })
            .map(|text| String::from_utf8_lossy(text.value).into_owned())
            .unwrap_or_default();
        return Err(Error::Timestamp(format!(
            "the timestamp authority refused the request (status {granted}{}{text})",
            if text.is_empty() { "" } else { ": " }
        )));
    }
    let token = fields.expect(der::SEQUENCE).map_err(not_der)?;
    fields.finish().map_err(not_der)?;
    let time = check(token, signature, nonce)?;
    Ok(Token {
        der: token.raw.to_vec(),
        time,
    })
}

/// Checks that the TimeStampToken `token` timestamps `signature` with
/// `nonce`, and returns its time.
fn check(token: der::Tlv<'_>, signature: &[u8], nonce: u64) -> Result<String, Error> {
    let mut content_info = token.contents();
    if content_info.expect(der::OID)?.value != oid::SIGNED_DATA {
        return Err(Error::Timestamp(
            "the timestamp is not SignedData".to_owned(),
        ));
    }
    let mut explicit = content_info.expect(der::context(0))?.contents();
    content_info.finish()?;
    let mut signed_data = explicit.expect(der::SEQUENCE)?.contents();
    explicit.finish()?;
    signed_data.small_integer()?;
    signed_data.expect(der::SET)?;
    let mut encapsulated = signed_data.expect(der::SEQUENCE)?.contents();
    if encapsulated.expect(der::OID)?.value != oid::TST_INFO {
        return Err(Error::Timestamp(
            "the timestamp holds no TSTInfo".to_owned(),
        ));
    }
    let mut explicit = encapsulated.expect(der::context(0))?.contents();
    encapsulated.finish()?;
    let tst_info = explicit.expect(der::OCTET_STRING)?.value;
    explicit.finish()?;

    let mut info = der::single(tst_info)?.expect_tag(der::SEQUENCE)?.contents();
    info.small_integer()?;
    info.expect(der::OID)?; // policy
    let mut imprint = info.expect(der::SEQUENCE)?.contents();
    let algorithm = imprint.algorithm()?;
    let hashed = imprint.expect(der::OCTET_STRING)?.value;
    imprint.finish()?;
    if algorithm != oid::SHA256 || hashed != Sha256::digest(signature).as_slice() {
        return Err(Error::Timestamp(
            "the timestamp is of something other than this signature".to_owned(),
        ));
    }
    info.expect(der::INTEGER)?; // serialNumber
    let time = info.expect(der::GENERALIZED_TIME)?.value;
    info.optional(der::SEQUENCE)?; // accuracy
    info.optional(der::BOOLEAN)?; // ordering
    let answered = info
        .optional(der::INTEGER)?
        .map(|nonce| Reader::new(nonce.raw, 0).small_integer())
        .transpose()?;
    if answered != Some(nonce) {
        return Err(Error::Timestamp(
            "the timestamp does not answer this request".to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(time).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn accepts_the_token_for_this_signature_and_nonce() {
        let request = request(b"signature", 42);
        let response = testing::timestamp_response(&request);
        let token = token(&response, b"signature", 42).unwrap();
        assert_eq!(token.time, testing::TIMESTAMP_TIME);
        assert!(super::token(&response, b"another", 42).is_err());
        assert!(super::token(&response, b"signature", 43).is_err());
    }

    #[test]
    fn reports_a_refusal() {
        // status 2 (rejection) with a reason.
        let response = der::sequence(&[&der::sequence(&[
            &der::small_integer(2),
            &der::sequence(&[&der::tlv(der::UTF8_STRING, b"bad request")]),
        ])]);
        let error = token(&response, b"signature", 1).unwrap_err().to_string();
        assert!(error.contains("status 2: bad request"), "{error}");
        assert!(token(b"<html>", b"signature", 1).is_err());
    }
}
