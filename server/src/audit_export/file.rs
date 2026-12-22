//! The JSON-lines file.
//!
//! The file is opened by its path for each batch rather than kept open, so
//! logrotate, or anyone, may rename or replace it at any time without telling
//! the server.
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// How every line starts, to tell the end of an interrupted one from the end
/// of another program's file.
const LINE_START: &[u8] = br#"{"sequence":"#;
const CHUNK: u64 = 64 * 1024;

/// Appends whole lines to the file at `path`, which are on the disk once this
/// returns, and in the file `path` names rather than one just rotated away.
pub fn append(path: &Path, lines: &[u8]) -> io::Result<()> {
    for _ in 0..3 {
        if append_once(path, lines)? {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "the file is replaced each time it is written",
    ))
}

/// `false` if the file was renamed, removed or replaced meanwhile. Whoever
/// did may have read it (to compress it, say) before the lines were in, so
/// they must be written again.
fn append_once(path: &Path, lines: &[u8]) -> io::Result<bool> {
    let existing = match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    // Opening a pipe would wait for its reader.
    if existing
        .as_ref()
        .is_some_and(|metadata| !metadata.is_file())
    {
        return Err(io::Error::other("not a regular file"));
    }
    // An existing file keeps the mode its owner, or logrotate, gave it.
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    end_interrupted_line(&mut file)?;
    file.write_all(lines)?;
    file.sync_data()?;
    if existing.is_none()
        && let Some(directory) = path.parent()
    {
        File::open(directory)?.sync_all()?;
    }
    match std::fs::metadata(path) {
        Ok(named) => Ok(same_file(&named, &file.metadata()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Windows doesn't rename a file that is open for writing.
#[cfg(not(unix))]
fn same_file(_: &Metadata, _: &Metadata) -> bool {
    true
}

/// Leaves the file ending in a whole line. A crash or a full disk can cut the
/// last line short; its event wasn't counted as delivered, so the line comes
/// again whole and the piece is removed. A piece that isn't an event's, or
/// can't be removed (from an append-only file), is ended as a line of its own.
fn end_interrupted_line(file: &mut File) -> io::Result<()> {
    let mut start = file.metadata()?.len();
    let mut piece = Vec::new();
    while start > 0 {
        let chunk_start = start.saturating_sub(CHUNK);
        file.seek(SeekFrom::Start(chunk_start))?;
        let mut chunk = Vec::new();
        Read::by_ref(file)
            .take(start - chunk_start)
            .read_to_end(&mut chunk)?;
        let newline = chunk.iter().rposition(|byte| *byte == b'\n');
        let tail = chunk.split_off(newline.map_or(0, |at| at + 1));
        start -= tail.len() as u64;
        piece.splice(0..0, tail);
        if newline.is_some() {
            break;
        }
    }
    if piece.is_empty() {
        return Ok(());
    }
    let compared = piece.len().min(LINE_START.len());
    if piece[..compared] == LINE_START[..compared] && file.set_len(start).is_ok() {
        return Ok(());
    }
    file.write_all(b"\n")
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const FIRST: &str = "{\"sequence\":1}\n";
    const SECOND: &str = "{\"sequence\":2}\n";

    #[test]
    fn a_new_file_is_private_and_an_existing_one_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        append(&path, FIRST.as_bytes()).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        append(&path, SECOND.as_bytes()).unwrap();
        assert_eq!(mode(&path), 0o640);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{FIRST}{SECOND}")
        );
    }

    #[test]
    fn an_interrupted_line_is_removed_before_it_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let long = format!("{{\"sequence\":2,\"a\":\"{}", "x".repeat(200_000));
        for piece in ["{", "{\"seq", "{\"sequence\":2,\"id\":\"0", &long] {
            for before in ["", FIRST] {
                std::fs::write(&path, format!("{before}{piece}")).unwrap();
                append(&path, SECOND.as_bytes()).unwrap();
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    format!("{before}{SECOND}")
                );
            }
        }
        // Another program's text is kept.
        std::fs::write(&path, "no newline").unwrap();
        append(&path, SECOND.as_bytes()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("no newline\n{SECOND}")
        );
    }

    #[test]
    fn a_renamed_file_is_left_and_a_new_one_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        append(&path, FIRST.as_bytes()).unwrap();
        std::fs::rename(&path, dir.path().join("audit.jsonl.1")).unwrap();
        append(&path, SECOND.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SECOND);
    }

    #[test]
    fn only_a_regular_file_is_written() {
        let dir = tempfile::tempdir().unwrap();
        assert!(append(dir.path(), FIRST.as_bytes()).is_err());
        assert!(append(&dir.path().join("missing/audit.jsonl"), FIRST.as_bytes()).is_err());
    }
}
