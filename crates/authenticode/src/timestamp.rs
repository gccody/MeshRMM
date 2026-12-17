//! RFC 3161 timestamps of a signature, which keep it valid after its
//! certificate expires. Authenticode timestamps the signature value: the
//! request's message imprint is its SHA-256 digest.
//!
//! The server sends [`request`] to a timestamp authority (as
//! `application/timestamp-query`) and passes the answer to [`token`], which
//! checks that the authority signed it. Whether Windows trusts the authority
//! is for Windows to decide: nothing here knows which roots it trusts.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::cms::SignedData;
use crate::der::{self, Reader};
use crate::{Error, oid};

/// The media type of a request.
pub const REQUEST_TYPE: &str = "application/timestamp-query";
/// The media type of an answer.
pub const RESPONSE_TYPE: &str = "application/timestamp-reply";
/// How far a timestamp's time may be from the clock of the computer that
/// asked for it. An authority dates a request when it gets it, so anything
/// further off is an authority or a clock gone wrong.
pub const MAX_CLOCK_DIFFERENCE: Duration = Duration::from_secs(24 * 60 * 60);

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
    /// The authority's name, from its certificate.
    pub authority: String,
}

/// The token in the TimeStampResp `response`, once it's checked to be a
/// timestamp of `signature` answering the request with `nonce`, signed by a
/// time-stamping authority's certificate it includes, and dated within
/// [`MAX_CLOCK_DIFFERENCE`] of `now`.
pub fn token(
    response: &[u8],
    signature: &[u8],
    nonce: u64,
    now: SystemTime,
) -> Result<Token, Error> {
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
    check(token.raw, signature, nonce, now).map_err(|error| {
        Error::Timestamp(match error {
            Error::Timestamp(reason) => reason,
            Error::Malformed(reason) => format!("the timestamp is malformed: {reason}"),
            Error::BadSignature(reason) => {
                format!("the timestamp's signature is not valid: {reason}")
            }
            Error::Unsupported(what) => {
                format!("the timestamp uses {what}, which MeshRMM does not support")
            }
            other => format!("the timestamp is not valid: {other}"),
        })
    })
}

/// Checks the TimeStampToken `token`; see [`token`].
fn check(token: &[u8], signature: &[u8], nonce: u64, now: SystemTime) -> Result<Token, Error> {
    let signed_data = SignedData::parse(token, 0)?;
    if signed_data.content_type != oid::TST_INFO {
        return Err(Error::Timestamp(
            "the timestamp holds no TSTInfo".to_owned(),
        ));
    }
    let tst_info = signed_data.content.expect_tag(der::OCTET_STRING)?.value;
    let authority = signed_data.verify(tst_info)?;
    if !authority.stamps_time() {
        return Err(Error::Timestamp(format!(
            "the timestamp's signer, {}, is not a time-stamping authority: its certificate's extended key usage isn't critical time stamping",
            authority.subject_name()
        )));
    }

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
    let time = String::from_utf8_lossy(time).into_owned();
    let stamped = generalized_time(&time).ok_or_else(|| {
        Error::Timestamp(format!("the timestamp's time {time:?} is not a valid time"))
    })?;
    let now = seconds(now);
    if stamped.abs_diff(now) > MAX_CLOCK_DIFFERENCE.as_secs() {
        return Err(Error::Timestamp(format!(
            "the timestamp's time, {time}, is more than a day from this computer's clock, {}; check the clock, or the time-stamping service",
            generalized(now)
        )));
    }
    Ok(Token {
        der: token.to_vec(),
        time,
        authority: authority.subject_name(),
    })
}

/// Seconds since the Unix epoch, negative before it.
fn seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |s| -s),
    }
}

/// The time the GeneralizedTime `text` (`YYYYMMDDhhmmss[.s]Z`) names, in
/// seconds since the Unix epoch.
fn generalized_time(text: &str) -> Option<i64> {
    let (whole, rest) = text.split_at_checked(14)?;
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = |start: usize, end: usize| whole[start..end].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(4, 6)?, number(6, 8)?);
    let (hour, minute, second) = (number(8, 10)?, number(10, 12)?, number(12, 14)?);
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            &fraction[digits..]
        }
        None => rest,
    };
    let valid = zone == "Z"
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        // A leap second.
        && second <= 60;
    valid.then(|| days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// `seconds` since the Unix epoch as a GeneralizedTime.
pub(crate) fn generalized(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let second = seconds.rem_euclid(86_400);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}Z",
        second / 3600,
        second % 3600 / 60,
        second % 60
    )
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, Stamp, Usage};

    fn stamped(stamp: &Stamp) -> Result<Token, Error> {
        let request = request(b"signature", 42);
        token(
            &testing::timestamp_response_with(&request, stamp),
            b"signature",
            42,
            SystemTime::now(),
        )
    }

    fn refused(stamp: &Stamp, reason: &str) {
        let error = stamped(stamp).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }

    #[test]
    fn accepts_the_token_for_this_signature_and_nonce() {
        let request = request(b"signature", 42);
        let response = testing::timestamp_response(&request);
        let now = SystemTime::now();
        let token = token(&response, b"signature", 42, now).unwrap();
        assert!(
            generalized_time(&token.time)
                .unwrap()
                .abs_diff(seconds(now))
                < 60
        );
        assert_eq!(token.authority, "MeshRMM test timestamps");
        assert!(super::token(&response, b"another", 42, now).is_err());
        assert!(super::token(&response, b"signature", 43, now).is_err());
    }

    #[test]
    fn reports_a_refusal() {
        // status 2 (rejection) with a reason.
        let response = der::sequence(&[&der::sequence(&[
            &der::small_integer(2),
            &der::sequence(&[&der::tlv(der::UTF8_STRING, b"bad request")]),
        ])]);
        let now = SystemTime::now();
        let error = token(&response, b"signature", 1, now)
            .unwrap_err()
            .to_string();
        assert!(error.contains("status 2: bad request"), "{error}");
        assert!(token(b"<html>", b"signature", 1, now).is_err());
    }

    #[test]
    fn only_a_time_stamping_authority_s_signature_dates_a_signature() {
        stamped(&Stamp::default()).unwrap();
        // A token nobody signed, as anyone between the server and the
        // authority could make up.
        refused(
            &Stamp {
                unsigned: true,
                ..Stamp::default()
            },
            "the timestamp is malformed",
        );
        // Signed with a key that isn't its certificate's.
        refused(
            &Stamp {
                other_key: true,
                ..Stamp::default()
            },
            "signer's signature does not verify",
        );
        // Without the authority's certificate.
        refused(
            &Stamp {
                certificate: false,
                ..Stamp::default()
            },
            "does not include the signer's certificate",
        );
        // The TSTInfo changed after the authority signed it.
        refused(
            &Stamp {
                changed_after_signing: true,
                ..Stamp::default()
            },
            "do not match the signed content",
        );
        // Signed attributes that call it something other than a TSTInfo.
        refused(
            &Stamp {
                content_type_attribute: oid::DATA,
                ..Stamp::default()
            },
            "name another content type",
        );
        // Content that isn't a TSTInfo at all.
        refused(
            &Stamp {
                content_type: oid::DATA,
                ..Stamp::default()
            },
            "holds no TSTInfo",
        );
        // A second signer.
        refused(
            &Stamp {
                second_signer: true,
                ..Stamp::default()
            },
            "more than one signer",
        );
        // Signers that aren't time-stamping authorities, as RFC 3161 has
        // them.
        for usage in [Usage::NotCritical, Usage::CodeSigning, Usage::None] {
            refused(
                &Stamp {
                    usage,
                    ..Stamp::default()
                },
                "is not a time-stamping authority",
            );
        }
    }

    #[test]
    fn a_timestamp_is_dated_near_this_computer_s_clock() {
        let now = seconds(SystemTime::now());
        let at = |seconds: i64| Stamp {
            time: generalized(seconds),
            ..Stamp::default()
        };
        stamped(&at(now - 3600)).unwrap();
        stamped(&at(now + 3600)).unwrap();
        refused(&at(now - 2 * 86_400), "more than a day");
        refused(&at(now + 2 * 86_400), "more than a day");
        refused(&at(0), "more than a day");
        refused(
            &Stamp {
                time: "20261317120000Z".to_owned(),
                ..Stamp::default()
            },
            "not a valid time",
        );
    }

    #[test]
    fn reads_generalized_times() {
        assert_eq!(generalized_time("19700101000000Z"), Some(0));
        assert_eq!(generalized_time("20261217120000Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20261217120000.123Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20240229235960Z"), Some(1_709_251_200));
        for wrong in [
            "",
            "20261217120000",
            "20261217120000+0100",
            "2026121712000Z",
            "20261217120000.Z",
            "20261317120000Z",
            "20261200120000Z",
            "20261217240000Z",
            "2026121712x000Z",
        ] {
            assert_eq!(generalized_time(wrong), None, "{wrong}");
        }
        for seconds in [0, 1_797_508_800, 951_782_400, -86_400, 4_102_444_799] {
            assert_eq!(
                generalized_time(&generalized(seconds)),
                Some(seconds),
                "{seconds}"
            );
        }
    }
}
