//! The RFC 3161 timestamp tokens a server has dated each Windows signature
//! with (`timestamp::token` in `crates/authenticode`). The server asks a
//! time-stamping service for them over plain HTTP by default, so anyone
//! between the two can answer, and the server keeps what it accepts in every
//! signed build until it signs them again.
//!
//! The fuzzer edits an answer a stand-in authority signed (some bytes
//! written over it, its end cut or extended) or makes up an answer of its
//! own. Whatever the check accepts must answer the request, and must hold
//! the TSTInfo the authority signed, since nothing but the authority's key
//! can sign another: an edit may only have touched what its signature
//! doesn't cover, such as the rest of its certificate. That includes the
//! name the token reports, which only the authority's CA vouches for: the
//! server can't check the CA's signature, but Windows does.
#![no_main]

use std::{sync::LazyLock, time::SystemTime};

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use meshrmm_authenticode::{testing, timestamp};

const SIGNATURE: &[u8] = b"the signature being dated";
const NONCE: u64 = 0x0123_4567_89ab_cdef;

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

/// The authority's answer to the request for `SIGNATURE` with `NONCE`, when
/// it was made, the token it holds, and the TSTInfo the authority signed.
static ANSWERED: LazyLock<(Vec<u8>, SystemTime, timestamp::Token, Vec<u8>)> = LazyLock::new(|| {
    let now = SystemTime::now();
    let answer = testing::timestamp_response(&timestamp::request(SIGNATURE, NONCE));
    let token = timestamp::token(&answer, SIGNATURE, NONCE, now).unwrap();
    let tst_info = tst_info(&token.der).expect("the stand-in's token holds a TSTInfo");
    (answer, now, token, tst_info)
});

fuzz_target!(|answer: Answer| {
    let (original, now, signed, tst_info) = &*ANSWERED;
    let answer = match answer {
        Answer::Edited { edits, length } => {
            let mut edited = original.clone();
            for (offset, bytes) in edits {
                let start = usize::from(offset) % edited.len();
                let end = (start + bytes.len()).min(edited.len());
                edited[start..end].copy_from_slice(&bytes[..end - start]);
            }
            if let Some(length) = length {
                edited.resize(usize::from(length), 0);
            }
            edited
        }
        Answer::Own(answer) => answer,
    };
    let Ok(token) = timestamp::token(&answer, SIGNATURE, NONCE, *now) else {
        return;
    };
    assert_eq!(token.time, signed.time, "the token dates another time");
    assert_eq!(
        self::tst_info(&token.der).as_ref(),
        Some(tst_info),
        "the token holds a TSTInfo the authority didn't sign"
    );
    // It answers only this request.
    assert!(timestamp::token(&answer, b"another signature", NONCE, *now).is_err());
    assert!(timestamp::token(&answer, SIGNATURE, NONCE + 1, *now).is_err());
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
/// follows the element.
fn element(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *input.first()? != tag {
        return None;
    }
    let (length, header) = match *input.get(1)? {
        length @ 0..=0x7f => (usize::from(length), 2),
        0x81 => (usize::from(*input.get(2)?), 3),
        0x82 => (
            usize::from(u16::from_be_bytes([*input.get(2)?, *input.get(3)?])),
            4,
        ),
        _ => return None,
    };
    let end = length.checked_add(header)?;
    Some((input.get(header..end)?, input.get(end..)?))
}
