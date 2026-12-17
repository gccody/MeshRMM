//! The parts of a PE file that Authenticode concerns: the checksum and the
//! certificate table's directory entry, which its hash skips, and the
//! certificate table at the end of the file, which holds the signature.
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

use sha2::{Digest, Sha256};

use crate::Error;

/// Headers larger than this aren't a MeshRMM build.
const HEADER_LIMIT: u64 = 64 * 1024;
const PE32: u16 = 0x10b;
const PE32_PLUS: u16 = 0x20b;
const SECTION_HEADER_BYTES: usize = 40;
const WIN_CERT_REVISION_2_0: u16 = 0x0200;
const WIN_CERT_TYPE_PKCS_SIGNED_DATA: u16 = 0x0002;
/// `dwLength`, `wRevision` and `wCertificateType`.
const WIN_CERTIFICATE_HEADER_BYTES: usize = 8;

/// Where a PE file's Authenticode fields are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The file's length.
    pub len: u64,
    /// The optional header's CheckSum, which the hash skips.
    checksum: u64,
    /// The certificate table's entry in the data directories, which the
    /// hash skips.
    certificate_directory: u64,
    /// The certificate table, when the file is signed. It ends the file.
    pub certificate_table: Option<Range<u64>>,
}

impl Layout {
    /// Reads the layout from `headers`, the start of a file of `len` bytes
    /// (all of it, or at least its headers and section table).
    pub fn parse(headers: &[u8], len: u64) -> Result<Self, Error> {
        let u16_at = |offset: usize| -> Result<u16, Error> {
            headers
                .get(offset..offset + 2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                .ok_or(Error::NotPe)
        };
        let u32_at = |offset: usize| -> Result<u32, Error> {
            headers
                .get(offset..offset + 4)
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                .ok_or(Error::NotPe)
        };
        if headers.get(..2) != Some(b"MZ") {
            return Err(Error::NotPe);
        }
        let pe = u32_at(0x3c)? as usize;
        if headers.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err(Error::NotPe);
        }
        let coff = pe + 4;
        let sections = usize::from(u16_at(coff + 2)?);
        let optional_size = usize::from(u16_at(coff + 16)?);
        let optional = coff + 20;
        let (directories, count_offset) = match u16_at(optional)? {
            PE32 => (optional + 96, optional + 92),
            PE32_PLUS => (optional + 112, optional + 108),
            _ => return Err(Error::NotPe),
        };
        // The certificate table is the fifth directory.
        let certificate_directory = directories + 4 * 8;
        if u32_at(count_offset)? < 5 || optional + optional_size < certificate_directory + 8 {
            return Err(Error::Malformed(
                "the PE file has no certificate table entry",
            ));
        }
        let size_of_headers = u64::from(u32_at(optional + 60)?);
        let section_table = optional + optional_size;
        let section_table_end = section_table + sections * SECTION_HEADER_BYTES;
        if section_table_end as u64 > size_of_headers || size_of_headers > len {
            return Err(Error::Malformed("the PE file's headers are inconsistent"));
        }
        let mut image_end = size_of_headers;
        for section in 0..sections {
            let header = section_table + section * SECTION_HEADER_BYTES;
            let size = u64::from(u32_at(header + 16)?);
            let start = u64::from(u32_at(header + 20)?);
            if size == 0 {
                continue;
            }
            let end = start + size;
            if end > len {
                return Err(Error::Malformed(
                    "a PE section extends past the end of the file",
                ));
            }
            image_end = image_end.max(end);
        }

        let table_offset = u64::from(u32_at(certificate_directory)?);
        let table_size = u64::from(u32_at(certificate_directory + 4)?);
        let certificate_table = match (table_offset, table_size) {
            (0, 0) => None,
            (offset, size) => {
                // The table holds the last bytes of the file and starts on
                // an 8-byte boundary after everything the image maps.
                if offset % 8 != 0
                    || size < WIN_CERTIFICATE_HEADER_BYTES as u64
                    || offset < image_end
                    || offset + size != len
                {
                    return Err(Error::Malformed(
                        "the PE file's certificate table is not where Authenticode puts it",
                    ));
                }
                Some(offset..len)
            }
        };
        Ok(Self {
            len,
            checksum: (optional + 64) as u64,
            certificate_directory: certificate_directory as u64,
            certificate_table,
        })
    }

    /// The ranges the Authenticode hash covers, in order, and how many zero
    /// bytes follow them.
    fn hashed(&self) -> ([Range<u64>; 3], u64) {
        let end = self
            .certificate_table
            .as_ref()
            .map_or(self.len, |table| table.start);
        // Signing pads the file to a multiple of 8 bytes with zeros before
        // adding the certificate table, and the hash covers that padding, so
        // an unsigned file is hashed as if padded.
        let padding = match self.certificate_table {
            Some(_) => 0,
            None => (8 - self.len % 8) % 8,
        };
        (
            [
                0..self.checksum,
                self.checksum + 4..self.certificate_directory,
                self.certificate_directory + 8..end,
            ],
            padding,
        )
    }
}

/// The Authenticode SHA-256 hash of the PE file `file`, as Windows computes
/// it over the signed file. It is the same before and after signing: an
/// unsigned file is hashed as if padded to a multiple of 8 bytes with zeros,
/// as signing pads it. MeshRMM's release key signs this hash of each
/// Windows build, so the signature still covers a build after a company
/// signs it.
///
/// So unsigned files that differ only in up to 7 zero bytes at their end
/// share a hash, as they share their signed form. That's harmless: Windows
/// doesn't load bytes past the image, and signing makes them the same file.
pub fn image_digest(file: &[u8]) -> Result<[u8; 32], Error> {
    let layout = Layout::parse(file, file.len() as u64)?;
    let (ranges, padding) = layout.hashed();
    let mut hasher = Sha256::new();
    for range in ranges {
        hasher.update(&file[range.start as usize..range.end as usize]);
    }
    hasher.update(&[0; 8][..padding as usize]);
    Ok(hasher.finalize().into())
}

/// [`image_digest`] of a file read from `reader`, a piece at a time.
pub fn image_digest_of(reader: &mut (impl Read + Seek)) -> Result<[u8; 32], Error> {
    let (layout, _) = read_layout(reader)?;
    let (ranges, padding) = layout.hashed();
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    for range in ranges {
        reader.seek(SeekFrom::Start(range.start))?;
        let mut left = range.end - range.start;
        while left > 0 {
            let piece = &mut buffer[..left.min(64 * 1024) as usize];
            reader.read_exact(piece)?;
            hasher.update(&*piece);
            left -= piece.len() as u64;
        }
    }
    hasher.update(&[0; 8][..padding as usize]);
    Ok(hasher.finalize().into())
}

/// The layout of the file `reader` reads, and its certificate table.
pub(crate) fn read_layout(reader: &mut (impl Read + Seek)) -> Result<(Layout, Vec<u8>), Error> {
    let len = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(0))?;
    let mut headers = Vec::new();
    reader
        .take(HEADER_LIMIT.min(len))
        .read_to_end(&mut headers)?;
    let layout = Layout::parse(&headers, len)?;
    let mut table = Vec::new();
    if let Some(range) = &layout.certificate_table {
        // A signature is tens of kilobytes; this one is a build's.
        if range.end - range.start > crate::SIGNATURE_LIMIT {
            return Err(Error::Malformed(
                "the PE file's certificate table is too large",
            ));
        }
        reader.seek(SeekFrom::Start(range.start))?;
        reader
            .take(range.end - range.start)
            .read_to_end(&mut table)?;
    }
    Ok((layout, table))
}

/// The PKCS #7 SignedData in a certificate table: one WIN_CERTIFICATE that
/// fills the table, holding exactly one DER element followed by nothing but
/// zero padding. Returns the element and its offset in the table.
pub(crate) fn signed_data(table: &[u8]) -> Result<(&[u8], usize), Error> {
    let malformed = || Error::Malformed("the PE file's certificate table is malformed");
    let header = table
        .get(..WIN_CERTIFICATE_HEADER_BYTES)
        .ok_or_else(malformed)?;
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let revision = u16::from_le_bytes([header[4], header[5]]);
    let kind = u16::from_le_bytes([header[6], header[7]]);
    if revision != WIN_CERT_REVISION_2_0 || kind != WIN_CERT_TYPE_PKCS_SIGNED_DATA {
        return Err(Error::Malformed(
            "the PE file's certificate is not a PKCS #7 signature",
        ));
    }
    // One entry, padded to 8 bytes, makes up the whole table.
    if length < WIN_CERTIFICATE_HEADER_BYTES || length.next_multiple_of(8) != table.len() {
        return Err(malformed());
    }
    let contents = &table[WIN_CERTIFICATE_HEADER_BYTES..];
    let mut reader = crate::der::Reader::new(contents, WIN_CERTIFICATE_HEADER_BYTES);
    let element = reader.read()?;
    let end = element.raw.len();
    if WIN_CERTIFICATE_HEADER_BYTES + end > length || contents[end..].iter().any(|&byte| byte != 0)
    {
        return Err(Error::Malformed(
            "the PE file's certificate table has data after its signature",
        ));
    }
    Ok((element.raw, WIN_CERTIFICATE_HEADER_BYTES))
}

/// `unsigned` with the PKCS #7 SignedData `signature` added: the file padded
/// to a multiple of 8 bytes with zeros, then a certificate table holding the
/// signature, which the data directory then points at. The checksum is left
/// as it is.
pub fn embed(unsigned: &[u8], signature: &[u8]) -> Result<Vec<u8>, Error> {
    let layout = Layout::parse(unsigned, unsigned.len() as u64)?;
    if layout.certificate_table.is_some() {
        return Err(Error::AlreadySigned);
    }
    let mut out = Vec::with_capacity(unsigned.len() + signature.len() + 16);
    out.extend_from_slice(unsigned);
    out.resize(unsigned.len().next_multiple_of(8), 0);
    let table_offset = out.len();
    let table_len = (WIN_CERTIFICATE_HEADER_BYTES + signature.len()).next_multiple_of(8);
    let table_offset_u32 = u32::try_from(table_offset).map_err(|_| Error::TooLarge)?;
    let table_len_u32 = u32::try_from(table_len).map_err(|_| Error::TooLarge)?;
    out.extend_from_slice(&table_len_u32.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_REVISION_2_0.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_TYPE_PKCS_SIGNED_DATA.to_le_bytes());
    out.extend_from_slice(signature);
    out.resize(table_offset + table_len, 0);
    let directory = layout.certificate_directory as usize;
    out[directory..directory + 4].copy_from_slice(&table_offset_u32.to_le_bytes());
    out[directory + 4..directory + 8].copy_from_slice(&table_len_u32.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// [`crate::testing::pe`] with a checksum, which the hash skips, and
    /// `overlay` after its section.
    pub(crate) fn pe(code: &[u8], overlay: &[u8]) -> Vec<u8> {
        let mut file = crate::testing::pe(code);
        let checksum = 0x84 + 20 + 64;
        file[checksum..checksum + 4].copy_from_slice(&0x1234_u32.to_le_bytes());
        file.extend_from_slice(overlay);
        file
    }

    #[test]
    fn reads_the_layout_of_an_unsigned_file() {
        let file = pe(b"code", b"");
        let layout = Layout::parse(&file, file.len() as u64).unwrap();
        assert_eq!(layout.certificate_table, None);
        assert_eq!(layout.checksum, 0x84 + 20 + 64);
        assert_eq!(layout.certificate_directory, 0x84 + 20 + 112 + 32);
    }

    #[test]
    fn the_hash_skips_the_checksum_and_the_certificate_table() {
        let file = pe(b"code", b"");
        let digest = image_digest(&file).unwrap();
        let mut changed = file.clone();
        changed[0x84 + 20 + 64] ^= 0xff;
        assert_eq!(image_digest(&changed).unwrap(), digest);
        let mut code = file.clone();
        code[0x200] ^= 1;
        assert_ne!(image_digest(&code).unwrap(), digest);

        let signed = embed(&file, &[0x30, 0x03, 0x02, 0x01, 0x01]).unwrap();
        assert_eq!(image_digest(&signed).unwrap(), digest);
        assert_eq!(
            image_digest_of(&mut std::io::Cursor::new(&signed)).unwrap(),
            digest
        );
        let layout = Layout::parse(&signed, signed.len() as u64).unwrap();
        let table = layout.certificate_table.unwrap();
        assert_eq!(table.start as usize, file.len());
        let (element, offset) = signed_data(&signed[table.start as usize..]).unwrap();
        assert_eq!((element, offset), (&[0x30, 0x03, 0x02, 0x01, 0x01][..], 8));
        assert!(matches!(
            embed(&signed, &[0x05, 0x00]),
            Err(Error::AlreadySigned)
        ));
    }

    #[test]
    fn an_unsigned_file_is_hashed_as_signing_pads_it() {
        // Not a multiple of 8 bytes long, as when a build has an overlay.
        let file = pe(b"code", b"overlay");
        assert_ne!(file.len() % 8, 0);
        let digest = image_digest(&file).unwrap();
        let signed = embed(&file, &[0x05, 0x00]).unwrap();
        let padded = file.len().next_multiple_of(8);
        assert_eq!(signed[0x200..file.len()], file[0x200..]);
        assert!(signed[file.len()..padded].iter().all(|&byte| byte == 0));
        assert_eq!(image_digest(&signed).unwrap(), digest);
        assert_eq!(
            image_digest_of(&mut std::io::Cursor::new(&file)).unwrap(),
            digest
        );
        // Padding with anything but zeros is another file.
        let mut other = signed.clone();
        other[file.len()] = 1;
        assert_ne!(image_digest(&other).unwrap(), digest);
    }

    #[test]
    fn refuses_a_certificate_table_inside_the_image_or_not_at_the_end() {
        let file = pe(b"code", b"");
        let signed = embed(&file, &[0x05, 0x00]).unwrap();
        let directory = 0x84 + 20 + 112 + 32;
        let point = |offset: u32, size: u32| {
            let mut changed = signed.clone();
            changed[directory..directory + 4].copy_from_slice(&offset.to_le_bytes());
            changed[directory + 4..directory + 8].copy_from_slice(&size.to_le_bytes());
            changed
        };
        let len = signed.len() as u32;
        let table = file.len() as u32;
        for (offset, size) in [
            (0x200, len - 0x200),         // over the code
            (table + 4, len - table - 4), // misaligned
            (table, len - table - 8),     // not at the end
            (table, 0),
            (0, 8),
        ] {
            assert!(
                image_digest(&point(offset, size)).is_err(),
                "{offset:#x}+{size:#x}"
            );
        }
        let mut appended = signed.clone();
        appended.extend_from_slice(&[0; 8]);
        assert!(image_digest(&appended).is_err());
    }

    #[test]
    fn the_signature_is_the_only_thing_in_its_table() {
        let file = pe(b"code", b"");
        let signed = embed(&file, &[0x05, 0x00]).unwrap();
        let table = &signed[file.len()..];
        assert_eq!(table.len(), 16);
        let mut extra = table.to_vec();
        extra[12] = 1;
        assert!(signed_data(&extra).is_err());
        let mut revision = table.to_vec();
        revision[5] = 1;
        assert!(signed_data(&revision).is_err());
        let mut length = table.to_vec();
        length[0] = 24;
        assert!(signed_data(&length).is_err());
    }

    #[test]
    fn refuses_what_is_not_a_pe_file() {
        for file in [&b""[..], b"MZ", b"#!/bin/sh\n", &[0; 0x400]] {
            assert!(matches!(image_digest(file), Err(Error::NotPe)), "{file:?}");
        }
        let mut truncated = pe(b"code", b"");
        truncated.truncate(0x300);
        assert!(image_digest(&truncated).is_err());
    }
}
