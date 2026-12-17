//! The Authenticode signatures of Windows builds (`crates/authenticode`). A
//! Windows Agent and viewer check the signature of every update they
//! download before they know the update is the release's, so a server can
//! make them read any signature, and the Agent's installer reads its own,
//! whose enrollment slot anyone who passes the installer on can change.
//!
//! The fuzzer edits a signature a server made (some bytes written over it,
//! its end cut or extended), edits the signed file anywhere and writes the
//! edited file's digest into the signature, as someone changing the code
//! would, or makes up a certificate table or a whole file. Whatever the
//! check accepts must cover the file as it is and name the server the key
//! signed for, since nothing but that key can sign: it must be the signed
//! build, except where Authenticode lets a file differ (the checksum, the
//! certificate table and its entry). Reading it a piece at a time must find
//! the same, and writing an enrollment into the slot of a signature it
//! accepts must keep the signature.
#![no_main]

use std::{io::Cursor, sync::LazyLock, time::SystemTime};

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use meshrmm_authenticode::{
    Layout, Statement, ToBeSigned, embed, enrollment, image_digest, testing, timestamp, verify,
    verify_file,
};

const ORIGIN: &str = "https://rmm.example.com";

#[derive(Arbitrary, Debug)]
struct Input {
    table: Table,
    /// What to write into the slot of a signature the check accepts.
    enrollment: Vec<u8>,
}

#[derive(Arbitrary, Debug)]
enum Table {
    /// The signature a server made, with `bytes` written over it at each
    /// offset, then cut or extended with zeros to `length`.
    Edited {
        edits: Vec<(u16, Vec<u8>)>,
        length: Option<u16>,
    },
    /// The signed build with `bytes` written over it at each offset, and
    /// the signature's image digest replaced with the edited file's.
    Rewritten { edits: Vec<(u32, Vec<u8>)> },
    /// A certificate table of the fuzzer's own.
    Own(Vec<u8>),
    /// A file of the fuzzer's own.
    File(Vec<u8>),
}

/// An Agent build, and the signature a server made for it.
static SIGNED: LazyLock<(Vec<u8>, Vec<u8>)> = LazyLock::new(|| {
    let build = testing::pe(b"agent");
    let signer = testing::TestSigner::new("Contoso Ltd");
    let to_be_signed = ToBeSigned::new(
        &image_digest(&build).unwrap(),
        &Statement {
            origin: Some(ORIGIN),
            program_name: Some("MeshRMM Agent"),
            enrollment_slot: true,
        },
    );
    let signature = signer.signature(to_be_signed.message());
    let token = timestamp::token(
        &testing::timestamp_response(&timestamp::request(&signature, 7)),
        &signature,
        7,
        SystemTime::now(),
        &[testing::timestamp_root()],
    )
    .unwrap();
    let signed_data = to_be_signed
        .finish(signer.certificates(), &signature, Some(&token.der))
        .unwrap();
    (build, signed_data)
});

fuzz_target!(|input: Input| {
    let (build, signed_data) = &*SIGNED;
    let file = match input.table {
        Table::Edited { edits, length } => {
            let mut edited = signed_data.clone();
            for (offset, bytes) in edits {
                let start = usize::from(offset) % edited.len();
                let end = (start + bytes.len()).min(edited.len());
                edited[start..end].copy_from_slice(&bytes[..end - start]);
            }
            if let Some(length) = length {
                edited.resize(usize::from(length), 0);
            }
            embed(build, &edited).unwrap()
        }
        Table::Rewritten { edits } => {
            let mut file = embed(build, signed_data).unwrap();
            let digest = image_digest(build).unwrap();
            for (offset, bytes) in edits {
                let start = usize::try_from(offset).unwrap() % file.len();
                let end = (start + bytes.len()).min(file.len());
                file[start..end].copy_from_slice(&bytes[..end - start]);
            }
            if let Ok(edited) = image_digest(&file)
                && let Some(at) = file
                    .windows(digest.len())
                    .position(|window| window == digest)
            {
                file[at..at + digest.len()].copy_from_slice(&edited);
            }
            file
        }
        Table::Own(table) => with_table(build, &table),
        Table::File(file) => file,
    };

    // Reading the headers a piece at a time, it reads no more than a
    // build's, so it may refuse an unsigned file that the other accepts,
    // but it must find the same signature.
    let accepted = |checked: Result<Option<_>, _>| checked.ok().flatten();
    let signature = accepted(verify(&file));
    assert_eq!(
        signature,
        accepted(verify_file(&mut Cursor::new(&file))),
        "reading the file a piece at a time found another signature"
    );
    let Some(signature) = signature else {
        return;
    };
    assert_eq!(signature.image_digest, image_digest(&file).unwrap());
    assert_eq!(signature.image_digest, image_digest(build).unwrap());
    assert_eq!(signature.signer.origin.as_deref(), Some(ORIGIN));
    // The file is the build, signed: only what Authenticode leaves out of
    // the digest may differ.
    let table = Layout::parse(&file, file.len() as u64)
        .unwrap()
        .certificate_table
        .unwrap();
    assert_eq!(table.start, build.len() as u64, "the image grew or shrank");
    let mut unsigned = file[..build.len()].to_vec();
    for field in [CHECKSUM..CHECKSUM + 4, DIRECTORY..DIRECTORY + 8] {
        unsigned[field.clone()].copy_from_slice(&build[field]);
    }
    assert!(unsigned == *build, "the signature covers a changed image");
    // The slot is among the unauthenticated attributes, which anyone can
    // change without breaking the signature: an edit to its attribute's
    // type leaves a signature with no slot, an installer with no enrollment.
    let Some(slot) = signature.enrollment_slot.clone() else {
        return;
    };
    let slot = usize::try_from(slot.start).unwrap()..usize::try_from(slot.end).unwrap();
    assert_eq!(slot.len(), enrollment::SLOT_BYTES);
    assert!(slot.end <= file.len());

    let mut enrolled = file.clone();
    if enrollment::write(&mut enrolled[slot.clone()], &input.enrollment).is_ok() {
        let again = verify(&enrolled)
            .expect("writing the slot broke the signature")
            .expect("writing the slot removed the signature");
        assert_eq!(again.signer, signature.signer);
        assert_eq!(again.enrollment_slot, signature.enrollment_slot);
        assert_eq!(
            enrollment::read(&enrolled[slot]).unwrap(),
            Some(&input.enrollment[..])
        );
    }
});

/// Where `testing::pe`'s headers hold the checksum and the certificate
/// table's entry in the PE32+ data directories, which the digest skips.
const CHECKSUM: usize = 0x84 + 20 + 64;
const DIRECTORY: usize = 0x84 + 20 + 112 + 4 * 8;

/// `build` with `table` as its certificate table.
fn with_table(build: &[u8], table: &[u8]) -> Vec<u8> {
    let mut file = build.to_vec();
    file.resize(file.len().next_multiple_of(8), 0);
    let start = u32::try_from(file.len()).unwrap();
    let length = u32::try_from(table.len()).unwrap();
    file.extend_from_slice(table);
    file[DIRECTORY..DIRECTORY + 4].copy_from_slice(&start.to_le_bytes());
    file[DIRECTORY + 4..DIRECTORY + 8].copy_from_slice(&length.to_le_bytes());
    file
}
