//! The enrollment slot of a signed Agent: a fixed-size unauthenticated
//! attribute of its Authenticode signature, which a server signs empty.
//!
//! Each Agent installer the website hands out is the server's signed build
//! with its enrollment written into the slot. The slot is outside what the
//! signature covers, and filling it changes no length, so the installer
//! stays validly signed; the installer then installs itself with the slot
//! emptied again. The slot holds a big-endian `u32` length, that many bytes
//! of enrollment JSON, and zeros; an empty slot is all zeros.
use crate::Error;
use crate::der;
use crate::oid;

/// The slot's size. An enrollment is under 300 bytes.
pub const SLOT_BYTES: usize = 2048;
const LENGTH_BYTES: usize = 4;

/// How the signature encodes the slot's attribute up to the slot itself: a
/// browser finds the slot in a signed build by searching its certificate
/// table for these bytes, which occur exactly once. The website has a copy
/// (`dashboard/features/enrollment/installer.ts`).
pub const SLOT_HEADER: [u8; 48] = [
    0x30, 0x82, 0x08, 0x2c, // the attribute, a SEQUENCE
    0x06, 0x22, // its type
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x14, 0x01, 0xbe, 0x40, 0x93, 0x7a, 0xe4, 0x10, 0x81, 0xd8, 0x70,
    0x83, 0xdb, 0x4e, 0x81, 0x8d, 0x33, 0x82, 0x91, 0x60, 0x85, 0xf8, 0xff, 0x0e, 0x86, 0xe5, 0x8b,
    0x70, 0x02, //
    0x31, 0x82, 0x08, 0x04, // its values, a SET of one
    0x04, 0x82, 0x08, 0x00, // the slot, an OCTET STRING
];

/// The attribute holding an empty slot.
pub(crate) fn empty_attribute() -> Vec<u8> {
    der::sequence(&[
        &der::oid(oid::MESHRMM_ENROLLMENT),
        &der::tlv(der::SET, &der::tlv(der::OCTET_STRING, &[0; SLOT_BYTES])),
    ])
}

/// The enrollment in `slot`, or `None` when it's empty.
pub fn read(slot: &[u8]) -> Result<Option<&[u8]>, Error> {
    if slot.len() != SLOT_BYTES {
        return Err(Error::Malformed("the enrollment slot has the wrong size"));
    }
    let (length, rest) = slot.split_at(LENGTH_BYTES);
    let length = u32::from_be_bytes([length[0], length[1], length[2], length[3]]) as usize;
    if length > rest.len() || rest[length..].iter().any(|&byte| byte != 0) {
        return Err(Error::Malformed("the enrollment slot is malformed"));
    }
    Ok((length > 0).then(|| &rest[..length]))
}

/// Writes `enrollment` into `slot`.
pub fn write(slot: &mut [u8], enrollment: &[u8]) -> Result<(), Error> {
    if slot.len() != SLOT_BYTES {
        return Err(Error::Malformed("the enrollment slot has the wrong size"));
    }
    if enrollment.is_empty() || enrollment.len() > SLOT_BYTES - LENGTH_BYTES {
        return Err(Error::TooLarge);
    }
    slot.fill(0);
    slot[..LENGTH_BYTES].copy_from_slice(&(enrollment.len() as u32).to_be_bytes());
    slot[LENGTH_BYTES..LENGTH_BYTES + enrollment.len()].copy_from_slice(enrollment);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_is_the_attribute_up_to_the_slot() {
        let attribute = empty_attribute();
        assert_eq!(attribute.len(), SLOT_HEADER.len() + SLOT_BYTES);
        assert_eq!(attribute[..SLOT_HEADER.len()], SLOT_HEADER);
    }

    #[test]
    fn holds_one_enrollment_or_none() {
        let mut slot = vec![0; SLOT_BYTES];
        assert_eq!(read(&slot).unwrap(), None);
        write(&mut slot, br#"{"server":"https://rmm.example.com"}"#).unwrap();
        assert_eq!(
            read(&slot).unwrap(),
            Some(&br#"{"server":"https://rmm.example.com"}"#[..])
        );
        write(&mut slot, b"{}").unwrap();
        assert_eq!(read(&slot).unwrap(), Some(&b"{}"[..]));
        slot.fill(0);
        assert_eq!(read(&slot).unwrap(), None);

        assert!(write(&mut slot, &[b'x'; SLOT_BYTES - 3]).is_err());
        assert!(write(&mut slot, b"").is_err());
        write(&mut slot, &[b'x'; SLOT_BYTES - 4]).unwrap();
        assert_eq!(read(&slot).unwrap().unwrap().len(), SLOT_BYTES - 4);
    }

    #[test]
    fn refuses_a_malformed_slot() {
        let mut slot = vec![0; SLOT_BYTES];
        write(&mut slot, b"{}").unwrap();
        // Bytes after the enrollment.
        slot[100] = 1;
        assert!(read(&slot).is_err());
        let mut long = vec![0; SLOT_BYTES];
        long[..4].copy_from_slice(&(SLOT_BYTES as u32).to_be_bytes());
        assert!(read(&long).is_err());
        assert!(read(&[0; 16]).is_err());
    }
}
