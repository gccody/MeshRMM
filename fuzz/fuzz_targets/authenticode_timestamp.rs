//! The RFC 3161 timestamp tokens a server has dated each Windows signature
//! with (`timestamp::token` in `crates/authenticode`). The server asks a
//! time-stamping service for them over plain HTTP by default, so anyone
//! between the two can answer, and the server keeps what it accepts in every
//! signed build until it signs them again.
//!
//! The fuzzer edits an answer (some bytes written over it, its end cut or
//! extended) or makes up an answer of its own, and checks it at a clock up to
//! a day and a half either side of the time stamped: at that time, anywhere
//! within a day and a half, or within nine hours of either day's limit. The
//! answers are a stand-in authority's, with a P-256 key that a test root
//! issued, with a P-384 key that an intermediate issued, or with a P-256 key
//! at the end of four intermediates, and DigiCert's and Microsoft's answers
//! to a request, with RSA keys their roots vouch for. Whatever the check
//! accepts must answer the request, must hold the TSTInfo the authority
//! signed, and must name its authority and root: nothing but the authority's
//! key can sign another TSTInfo, and nothing but the root's can vouch for
//! another authority, so an edit may only have touched what no signature
//! covers. It must also be dated within a day of the clock, and the answer as
//! it came is accepted exactly when it is.
#![no_main]

use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use meshrmm_authenticode::testing::{self, Algorithm, Chain, Named, Stamp};
use meshrmm_authenticode::timestamp::{self, MAX_CLOCK_DIFFERENCE};

/// When the stand-in authority stamps: 2026-12-17 20:26:14 UTC.
const STAMPED: u64 = 1_797_539_174;
const SIGNATURE: &[u8] = b"the signature being dated";
const NONCE: u64 = 0x0123_4567_89ab_cdef;
/// What DigiCert's and Microsoft's services dated, and the nonce asked with.
const REAL_SIGNATURE: &[u8] = include_bytes!("../../crates/authenticode/testdata/timestamped.bin");
const REAL_NONCE: u64 = 0x0D08_8627_A4D1_2E20;

#[derive(Arbitrary, Debug)]
struct Input {
    authority: Authority,
    answer: Answer,
    /// How far the clock is from the time stamped, if it is.
    clock: Option<Clock>,
}

#[derive(Arbitrary, Debug, Clone, Copy)]
enum Authority {
    P256,
    P384,
    FourIntermediates,
    DigiCert,
    Microsoft,
}

#[derive(Arbitrary, Debug)]
enum Answer {
    /// The authority's answer, with `bytes` written over it at each offset,
    /// then cut or extended with zeros to `length`.
    Edited {
        edits: Vec<(u16, Vec<u8>)>,
        length: Option<u16>,
    },
    /// An answer of the fuzzer's own.
    Own(Vec<u8>),
}

/// Where the clock is.
#[derive(Arbitrary, Debug)]
enum Clock {
    /// `from_edge` seconds from a day after the time stamped, or before it
    /// if `earlier`: within nine hours of the limit.
    NearTheLimit { earlier: bool, from_edge: i16 },
    /// `seconds`, taken modulo a day and a half, from the time stamped.
    Anywhere { seconds: i32 },
}

/// A day and a half, in seconds: as far as the fuzzer's clock goes either
/// way.
const DAY_AND_A_HALF: i64 = 36 * 60 * 60;

/// An authority's answer, what it answers, when it stamped, and the token
/// and TSTInfo it holds.
struct Answered {
    answer: Vec<u8>,
    signature: &'static [u8],
    nonce: u64,
    stamped: u64,
    token: timestamp::Token,
    tst_info: Vec<u8>,
}

/// The roots trusted for timestamps: the stand-in's and the real services'.
static ROOTS: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| {
    vec![
        testing::timestamp_root(),
        timestamp::DIGICERT_ROOT.to_vec(),
        timestamp::MICROSOFT_ROOT.to_vec(),
    ]
});

static ANSWERS: LazyLock<Vec<Answered>> = LazyLock::new(|| {
    let stand_in = |stamp: Stamp| {
        let request = timestamp::request(SIGNATURE, NONCE);
        (
            testing::timestamp_response_with(&request, &stamp),
            SIGNATURE,
            NONCE,
            STAMPED,
        )
    };
    let time = "20261217202614Z".to_owned();
    [
        stand_in(Stamp {
            time: time.clone(),
            ..Stamp::default()
        }),
        stand_in(Stamp {
            time: time.clone(),
            chain: Chain::Intermediate,
            named: Named::Both,
            algorithm: Algorithm::P384Sha384,
            ..Stamp::default()
        }),
        stand_in(Stamp {
            time,
            chain: Chain::Intermediates(4),
            ..Stamp::default()
        }),
        (
            include_bytes!("../../crates/authenticode/testdata/digicert.tsr").to_vec(),
            REAL_SIGNATURE,
            REAL_NONCE,
            1_797_539_174,
        ),
        (
            include_bytes!("../../crates/authenticode/testdata/microsoft.tsr").to_vec(),
            REAL_SIGNATURE,
            REAL_NONCE,
            1_797_539_176,
        ),
    ]
    .into_iter()
    .map(|(answer, signature, nonce, stamped)| {
        let token = timestamp::token(&answer, signature, nonce, at(stamped, 0), &ROOTS).unwrap();
        let tst_info = tst_info(&token.der).expect("the authority's token holds a TSTInfo");
        Answered {
            answer,
            signature,
            nonce,
            stamped,
            token,
            tst_info,
        }
    })
    .collect()
});

/// `offset` seconds after `seconds` since the Unix epoch.
fn at(seconds: u64, offset: i64) -> SystemTime {
    let time = UNIX_EPOCH + Duration::from_secs(seconds);
    if offset < 0 {
        time - Duration::from_secs(offset.unsigned_abs())
    } else {
        time + Duration::from_secs(offset.unsigned_abs())
    }
}

fuzz_target!(|input: Input| {
    let answered = &ANSWERS[input.authority as usize];
    let offset = input.clock.map_or(0, |clock| match clock {
        Clock::NearTheLimit { earlier, from_edge } => {
            let day = MAX_CLOCK_DIFFERENCE.as_secs() as i64;
            let from = day + i64::from(from_edge);
            if earlier { -from } else { from }
        }
        Clock::Anywhere { seconds } => i64::from(seconds) % DAY_AND_A_HALF,
    });
    let now = at(answered.stamped, offset);
    let within_a_day = offset.unsigned_abs() <= MAX_CLOCK_DIFFERENCE.as_secs();
    let (answer, unchanged) = match input.answer {
        Answer::Edited { edits, length } => {
            let mut edited = answered.answer.clone();
            for (offset, bytes) in edits {
                let start = usize::from(offset) % edited.len();
                let end = (start + bytes.len()).min(edited.len());
                edited[start..end].copy_from_slice(&bytes[..end - start]);
            }
            if let Some(length) = length {
                edited.resize(usize::from(length), 0);
            }
            let unchanged = edited == answered.answer;
            (edited, unchanged)
        }
        Answer::Own(answer) => {
            let unchanged = answer == answered.answer;
            (answer, unchanged)
        }
    };
    let checked = timestamp::token(&answer, answered.signature, answered.nonce, now, &ROOTS);
    if unchanged {
        assert_eq!(
            checked.is_ok(),
            within_a_day,
            "the answer as it came, at {offset} s from its time: {checked:?}"
        );
    }
    let Ok(token) = checked else {
        return;
    };
    assert!(within_a_day, "a token dated {offset} s from the clock");
    let signed = &answered.token;
    assert_eq!(token.time, signed.time, "the token dates another time");
    assert_eq!(
        self::tst_info(&token.der).as_ref(),
        Some(&answered.tst_info),
        "the token holds a TSTInfo the authority didn't sign"
    );
    assert_eq!(token.authority, signed.authority, "another authority");
    assert_eq!(token.root, signed.root, "another root");
    // It answers only this request.
    assert!(timestamp::token(&answer, b"another signature", answered.nonce, now, &ROOTS).is_err());
    assert!(
        timestamp::token(&answer, answered.signature, answered.nonce ^ 1, now, &ROOTS).is_err()
    );
    // And only a trusted root vouches for its authority.
    assert!(timestamp::token(&answer, answered.signature, answered.nonce, now, &[]).is_err());
});

/// The TSTInfo in the token `der`, found by walking its encoding by hand
/// rather than with the parser under test: ContentInfo { contentType, [0]
/// SignedData { version, digestAlgorithms, encapContentInfo { eContentType,
/// [0] OCTET STRING } } }.
fn tst_info(der: &[u8]) -> Option<Vec<u8>> {
    let (content_info, _) = element(der, 0x30)?;
    let (_, rest) = element(content_info, 0x06)?;
    let (explicit, _) = element(rest, 0xa0)?;
    let (signed_data, _) = element(explicit, 0x30)?;
    let (_, rest) = element(signed_data, 0x02)?;
    let (_, rest) = element(rest, 0x31)?;
    let (encapsulated, _) = element(rest, 0x30)?;
    let (_, rest) = element(encapsulated, 0x06)?;
    let (explicit, _) = element(rest, 0xa0)?;
    let (tst_info, _) = element(explicit, 0x04)?;
    Some(tst_info.to_vec())
}

/// The contents of the element with `tag` at the start of `input`, and what
/// follows the element. Its length may take up to four bytes, as the parser
/// under test allows.
fn element(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *input.first()? != tag {
        return None;
    }
    let first = *input.get(1)?;
    let (length, header) = match first {
        0..=0x7f => (usize::from(first), 2),
        0x81..=0x84 => {
            let count = usize::from(first & 0x7f);
            let bytes = input.get(2..2 + count)?;
            let length = bytes
                .iter()
                .fold(0_usize, |length, &byte| (length << 8) | usize::from(byte));
            (length, 2 + count)
        }
        _ => return None,
    };
    let end = length.checked_add(header)?;
    Some((input.get(header..end)?, input.get(end..)?))
}
