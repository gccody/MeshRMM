//! Strict DER: definite lengths in their shortest form and one-byte tags,
//! which is all an Authenticode signature, its certificates and a timestamp
//! use. Anything else is an error rather than a guess.
use crate::Error;

pub(crate) const BOOLEAN: u8 = 0x01;
pub(crate) const INTEGER: u8 = 0x02;
pub(crate) const BIT_STRING: u8 = 0x03;
pub(crate) const OCTET_STRING: u8 = 0x04;
pub(crate) const NULL: u8 = 0x05;
pub(crate) const OID: u8 = 0x06;
pub(crate) const UTF8_STRING: u8 = 0x0c;
pub(crate) const PRINTABLE_STRING: u8 = 0x13;
pub(crate) const IA5_STRING: u8 = 0x16;
pub(crate) const UTC_TIME: u8 = 0x17;
pub(crate) const GENERALIZED_TIME: u8 = 0x18;
pub(crate) const BMP_STRING: u8 = 0x1e;
pub(crate) const SEQUENCE: u8 = 0x30;
pub(crate) const SET: u8 = 0x31;

/// `[n]`, constructed: an explicit tag, or an implicit one on a SEQUENCE or SET.
pub(crate) const fn context(n: u8) -> u8 {
    0xa0 | n
}

/// `[n]`, primitive: an implicit tag on a string.
pub(crate) const fn context_primitive(n: u8) -> u8 {
    0x80 | n
}

/// One element: its tag, its contents, and where it sits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tlv<'a> {
    pub(crate) tag: u8,
    /// The contents octets.
    pub(crate) value: &'a [u8],
    /// The whole encoding, tag and length included.
    pub(crate) raw: &'a [u8],
    /// Where `value` starts, counted from the start of the outermost input.
    pub(crate) value_offset: usize,
}

impl<'a> Tlv<'a> {
    /// A reader over the contents of this constructed element.
    pub(crate) fn contents(&self) -> Reader<'a> {
        Reader {
            input: self.value,
            offset: self.value_offset,
        }
    }

    pub(crate) fn expect_tag(self, tag: u8) -> Result<Self, Error> {
        if self.tag == tag {
            Ok(self)
        } else {
            Err(Error::Malformed("an element has an unexpected tag"))
        }
    }
}

/// Reads a run of elements.
#[derive(Clone, Debug)]
pub(crate) struct Reader<'a> {
    input: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    /// Reads `input`, whose first byte is at `offset` in the outermost input.
    pub(crate) fn new(input: &'a [u8], offset: usize) -> Self {
        Self { input, offset }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// The tag of the next element, if any.
    pub(crate) fn peek_tag(&self) -> Option<u8> {
        self.input.first().copied()
    }

    pub(crate) fn read(&mut self) -> Result<Tlv<'a>, Error> {
        let malformed = || Error::Malformed("an element's length is invalid or truncated");
        let (&tag, rest) = self.input.split_first().ok_or_else(malformed)?;
        if tag & 0x1f == 0x1f {
            return Err(Error::Malformed("an element has a multi-byte tag"));
        }
        let (&first, mut rest) = rest.split_first().ok_or_else(malformed)?;
        let length = if first < 0x80 {
            usize::from(first)
        } else {
            let count = usize::from(first & 0x7f);
            // 0x80 is BER's indefinite length; DER has none.
            if count == 0 || count > 4 || rest.len() < count {
                return Err(malformed());
            }
            let (bytes, after) = rest.split_at(count);
            rest = after;
            if bytes[0] == 0 {
                return Err(Error::Malformed(
                    "an element's length is not in its shortest form",
                ));
            }
            let length = bytes
                .iter()
                .fold(0_usize, |length, &byte| (length << 8) | usize::from(byte));
            if length < 0x80 {
                return Err(Error::Malformed(
                    "an element's length is not in its shortest form",
                ));
            }
            length
        };
        if rest.len() < length {
            return Err(malformed());
        }
        let header = self.input.len() - rest.len();
        let raw = &self.input[..header + length];
        let tlv = Tlv {
            tag,
            value: &rest[..length],
            raw,
            value_offset: self.offset + header,
        };
        self.input = &self.input[raw.len()..];
        self.offset += raw.len();
        Ok(tlv)
    }

    pub(crate) fn expect(&mut self, tag: u8) -> Result<Tlv<'a>, Error> {
        self.read()?.expect_tag(tag)
    }

    /// The next element if it has `tag`.
    pub(crate) fn optional(&mut self, tag: u8) -> Result<Option<Tlv<'a>>, Error> {
        if self.peek_tag() == Some(tag) {
            self.read().map(Some)
        } else {
            Ok(None)
        }
    }

    /// Fails unless every element has been read.
    pub(crate) fn finish(&self) -> Result<(), Error> {
        if self.input.is_empty() {
            Ok(())
        } else {
            Err(Error::Malformed(
                "an element has unexpected trailing contents",
            ))
        }
    }

    /// Reads an INTEGER that fits in a `u64`, which must not be negative.
    pub(crate) fn small_integer(&mut self) -> Result<u64, Error> {
        let value = self.expect(INTEGER)?.value;
        check_integer(value)?;
        if value[0] & 0x80 != 0 || value.len() > 9 || (value.len() == 9 && value[0] != 0) {
            return Err(Error::Malformed("an integer is out of range"));
        }
        Ok(value
            .iter()
            .fold(0_u64, |number, &byte| (number << 8) | u64::from(byte)))
    }

    /// An AlgorithmIdentifier: the algorithm's OID, and whether its
    /// parameters are absent or NULL. Other parameters are refused.
    pub(crate) fn algorithm(&mut self) -> Result<&'a [u8], Error> {
        let mut algorithm = self.expect(SEQUENCE)?.contents();
        let oid = algorithm.expect(OID)?.value;
        if let Some(parameters) = algorithm.optional(NULL)?
            && !parameters.value.is_empty()
        {
            return Err(Error::Malformed(
                "an algorithm's NULL parameters are not empty",
            ));
        }
        algorithm.finish()?;
        Ok(oid)
    }
}

/// An INTEGER's contents must be minimal: no redundant leading byte.
pub(crate) fn check_integer(value: &[u8]) -> Result<(), Error> {
    match value {
        [] => Err(Error::Malformed("an integer is empty")),
        [0x00, next, ..] if next & 0x80 == 0 => {
            Err(Error::Malformed("an integer is not in its shortest form"))
        }
        [0xff, next, ..] if next & 0x80 != 0 => {
            Err(Error::Malformed("an integer is not in its shortest form"))
        }
        _ => Ok(()),
    }
}

/// Reads exactly one element from `input`, which must hold nothing else.
pub(crate) fn single(input: &[u8]) -> Result<Tlv<'_>, Error> {
    let mut reader = Reader::new(input, 0);
    let tlv = reader.read()?;
    reader.finish()?;
    Ok(tlv)
}

/// `tag`, the DER length of `contents`, and `contents`.
pub(crate) fn tlv(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(contents.len() + 6);
    out.push(tag);
    push_length(&mut out, contents.len());
    out.extend_from_slice(contents);
    out
}

pub(crate) fn push_length(out: &mut Vec<u8>, length: usize) {
    if length < 0x80 {
        out.push(length as u8);
        return;
    }
    let bytes = length.to_be_bytes();
    let skip = bytes.iter().take_while(|&&byte| byte == 0).count();
    out.push(0x80 | (bytes.len() - skip) as u8);
    out.extend_from_slice(&bytes[skip..]);
}

/// A constructed element holding `parts` in order.
pub(crate) fn constructed(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    tlv(tag, &parts.concat())
}

pub(crate) fn sequence(parts: &[&[u8]]) -> Vec<u8> {
    constructed(SEQUENCE, parts)
}

/// A SET OF, its elements sorted by their encodings as DER requires.
pub(crate) fn set_of(tag: u8, mut elements: Vec<Vec<u8>>) -> Vec<u8> {
    elements.sort();
    tlv(tag, &elements.concat())
}

pub(crate) fn oid(encoded: &[u8]) -> Vec<u8> {
    tlv(OID, encoded)
}

/// A non-negative INTEGER.
pub(crate) fn unsigned_integer(bytes: &[u8]) -> Vec<u8> {
    let trimmed = match bytes.iter().position(|&byte| byte != 0) {
        Some(first) => &bytes[first..],
        None => &[0][..],
    };
    if trimmed[0] & 0x80 != 0 {
        tlv(INTEGER, &[&[0][..], trimmed].concat())
    } else {
        tlv(INTEGER, trimmed)
    }
}

pub(crate) fn small_integer(value: u64) -> Vec<u8> {
    unsigned_integer(&value.to_be_bytes())
}

/// An AlgorithmIdentifier with NULL parameters, as RSA and SHA-2 use them.
pub(crate) fn algorithm_with_null(algorithm: &[u8]) -> Vec<u8> {
    sequence(&[&oid(algorithm), &[NULL, 0]])
}

/// An AlgorithmIdentifier with no parameters, as ECDSA uses it.
pub(crate) fn algorithm_without_parameters(algorithm: &[u8]) -> Vec<u8> {
    sequence(&[&oid(algorithm)])
}

/// UTF-16 big-endian, as a BMPString holds text.
pub(crate) fn bmp(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_it_writes() {
        for length in [0, 1, 0x7f, 0x80, 0xff, 0x100, 0xffff, 0x1_0000] {
            let contents = vec![7; length];
            let encoded = tlv(OCTET_STRING, &contents);
            let read = single(&encoded).unwrap();
            assert_eq!((read.tag, read.value.len()), (OCTET_STRING, length));
            assert_eq!(read.value_offset, encoded.len() - length);
            assert_eq!(read.raw, &encoded[..]);
        }
    }

    #[test]
    fn refuses_ber_and_truncation() {
        for encoded in [
            &[0x04, 0x80, 0x00, 0x00][..],      // indefinite length
            &[0x04, 0x81, 0x05, 1, 2, 3, 4, 5], // long form for a short length
            &[0x04, 0x82, 0x00, 0x80],          // a leading zero length byte
            &[0x04, 0x03, 1, 2],                // truncated
            &[0x1f, 0x81, 0x01, 0x00],          // multi-byte tag
            &[0x04],
            &[],
        ] {
            assert!(single(encoded).is_err(), "{encoded:02x?}");
        }
        assert!(single(&[0x04, 0x01, 0x00, 0x00]).is_err(), "trailing bytes");
    }

    #[test]
    fn integers_are_minimal() {
        assert_eq!(unsigned_integer(&[0x00, 0x00, 0x7f]), [INTEGER, 1, 0x7f]);
        assert_eq!(unsigned_integer(&[0x80]), [INTEGER, 2, 0x00, 0x80]);
        assert_eq!(unsigned_integer(&[0, 0]), [INTEGER, 1, 0]);
        let mut reader = Reader::new(&[INTEGER, 2, 0x01, 0x00], 0);
        assert_eq!(reader.small_integer().unwrap(), 256);
        for encoded in [
            &[INTEGER, 2, 0x00, 0x01][..],
            &[INTEGER, 2, 0xff, 0x80],
            &[INTEGER, 1, 0x80],
            &[INTEGER, 0],
        ] {
            assert!(
                Reader::new(encoded, 0).small_integer().is_err(),
                "{encoded:02x?}"
            );
        }
    }

    #[test]
    fn sets_are_sorted() {
        let set = set_of(SET, vec![vec![0x30, 1, 2], vec![0x04, 0], vec![0x30, 0]]);
        assert_eq!(set, [SET, 7, 0x04, 0, 0x30, 0, 0x30, 1, 2]);
    }
}
