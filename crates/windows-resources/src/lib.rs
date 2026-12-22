//! For the build scripts of the programs that run on Windows: embeds what
//! Windows shows about them, and has it load no library from beside them.
//!
//! Windows names a program by its version information: in notifications, in
//! Task Manager and in its properties. Without any it shows the file's name.
//!
//! The programs run from the Downloads folder, also as an administrator, so
//! nothing there may get into them. The linker marks the libraries they are
//! linked with to load only from the system directory, and the embedded
//! manifest keeps Windows from reading one from a file beside the program,
//! which could name others.
use std::path::{Path, PathBuf};

const RELEASE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../release.json");
/// LOAD_LIBRARY_SEARCH_SYSTEM32
const DEPENDENT_LOAD_FLAG: &str = "0x800";
/// Runs as whoever starts it, as without a manifest.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;

const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
const ENGLISH_UNITED_STATES: u16 = 0x0409;
const UTF_16: u16 = 1200;

/// Call it in the build script of the program `file_name`, which people know
/// as `name`. It does nothing unless the target is Windows with Microsoft's
/// linker.
pub fn embed(file_name: &str, name: &str) {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={RELEASE}");
    let target = |part: &str| std::env::var(format!("CARGO_CFG_TARGET_{part}")).unwrap_or_default();
    if target("OS") != "windows" || target("ENV") != "msvc" {
        return;
    }
    let resources = PathBuf::from(std::env::var_os("OUT_DIR").expect("a build script has OUT_DIR"))
        .join("windows.res");
    std::fs::write(
        &resources,
        resource_file(file_name, name, &release_version(Path::new(RELEASE))),
    )
    .unwrap_or_else(|error| panic!("failed to write {}: {error}", resources.display()));
    println!("cargo:rustc-link-arg-bins={}", resources.display());
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:{DEPENDENT_LOAD_FLAG}");
}

fn release_version(path: &Path) -> semver::Version {
    let contents = std::fs::read(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    let release: serde_json::Value = serde_json::from_slice(&contents)
        .unwrap_or_else(|error| panic!("invalid {}: {error}", path.display()));
    release["version"]
        .as_str()
        .and_then(|version| semver::Version::parse(version).ok())
        .unwrap_or_else(|| panic!("invalid release version in {}", path.display()))
}

/// A compiled resource file (`.res`), as `rc.exe` writes one.
fn resource_file(file_name: &str, name: &str, version: &semver::Version) -> Vec<u8> {
    let mut file = Vec::new();
    // An empty resource tells the linker that this is the 32-bit format.
    resource(&mut file, 0, 0, 0, &[]);
    resource(
        &mut file,
        RT_VERSION,
        1,
        ENGLISH_UNITED_STATES,
        &version_information(file_name, name, version),
    );
    resource(&mut file, RT_MANIFEST, 1, 0, MANIFEST.as_bytes());
    file
}

fn resource(file: &mut Vec<u8>, kind: u16, id: u16, language: u16, data: &[u8]) {
    const HEADER_BYTES: u32 = 32;
    file.extend((data.len() as u32).to_le_bytes());
    file.extend(HEADER_BYTES.to_le_bytes());
    // Numbers, not names.
    for number in [0xffff, kind, 0xffff, id] {
        file.extend(number.to_le_bytes());
    }
    // The data's version, its memory flags, language, version and characteristics.
    file.extend(0_u32.to_le_bytes());
    file.extend(0_u16.to_le_bytes());
    file.extend(language.to_le_bytes());
    file.extend([0; 8]);
    file.extend(data);
    pad(file);
}

fn pad(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

/// `VS_VERSIONINFO`.
fn version_information(file_name: &str, name: &str, version: &semver::Version) -> Vec<u8> {
    // A part of the version takes 16 bits here.
    let part = |number: u64| u32::from(u16::try_from(number).unwrap_or(u16::MAX));
    let high = part(version.major) << 16 | part(version.minor);
    let low = part(version.patch) << 16;
    let fixed: Vec<u8> = [
        0xfeef_04bd, // signature
        0x0001_0000, // version of this structure
        high,        // file version
        low,
        high, // product version
        low,
        0x3f,        // which flags count
        0,           // none is set
        0x0004_0004, // for Windows NT
        1,           // a program
        0,
        0,
        0,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let version = version.to_string();
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "MeshRMM"),
        ("FileDescription", name),
        ("FileVersion", &version),
        ("InternalName", file_name),
        ("OriginalFilename", &format!("{file_name}.exe")),
        ("ProductName", "MeshRMM"),
        ("ProductVersion", &version),
    ]
    .into_iter()
    .map(|(key, value)| text(key, value))
    .collect();
    let table = block(
        &format!("{ENGLISH_UNITED_STATES:04X}{UTF_16:04X}"),
        1,
        0,
        &[],
        &strings,
    );
    let translation = [ENGLISH_UNITED_STATES, UTF_16]
        .map(u16::to_le_bytes)
        .concat();
    let translation = block("Translation", 0, translation.len(), &translation, &[]);
    block(
        "VS_VERSION_INFO",
        0,
        fixed.len(),
        &fixed,
        &[
            block("StringFileInfo", 1, 0, &[], &[table]),
            block("VarFileInfo", 1, 0, &[], &[translation]),
        ],
    )
}

fn text(key: &str, value: &str) -> Vec<u8> {
    let value: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    // The length of text is in characters.
    let length = value.len();
    let value: Vec<u8> = value.into_iter().flat_map(u16::to_le_bytes).collect();
    block(key, 1, length, &value, &[])
}

/// A block of version information: its size, the length of its value, whether
/// that is text, its key, the value and the blocks in it.
fn block(key: &str, is_text: u16, length: usize, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut block = vec![0; 2];
    block.extend((length as u16).to_le_bytes());
    block.extend(is_text.to_le_bytes());
    block.extend(key.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes));
    pad(&mut block);
    block.extend(value);
    for child in children {
        pad(&mut block);
        block.extend(child);
    }
    // Without the padding that may follow.
    let size = (block.len() as u16).to_le_bytes();
    block[..2].copy_from_slice(&size);
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_of_the_release() {
        let _ = release_version(Path::new(RELEASE));
    }

    #[test]
    fn lays_out_a_block_as_windows_reads_it() {
        assert_eq!(
            text("Key", "ab"),
            [
                &[0x16, 0, 3, 0, 1, 0][..],
                &[b'K', 0, b'e', 0, b'y', 0, 0, 0, 0, 0],
                &[b'a', 0, b'b', 0, 0, 0],
            ]
            .concat()
        );
    }

    #[test]
    fn every_resource_starts_on_a_multiple_of_four() {
        let file = resource_file(
            "meshrmm-agent",
            "MeshRMM Agent",
            &semver::Version::new(1, 2, 3),
        );
        let mut kinds = Vec::new();
        let mut at = 0;
        while at < file.len() {
            assert_eq!(at % 4, 0);
            let length = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
            kinds.push(u16::from_le_bytes([file[at + 10], file[at + 11]]));
            at += (length(at) + length(at + 4)).next_multiple_of(4) as usize;
        }
        assert_eq!(at, file.len());
        assert_eq!(kinds, [0, RT_VERSION, RT_MANIFEST]);
    }
}
