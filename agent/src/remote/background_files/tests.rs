use super::*;
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("meshrmm-browser-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[test]
fn rejects_device_paths_and_unsafe_names() {
    let root = Path::new("C:\\");
    for name in [
        "",
        ".",
        "..",
        "../escape",
        "a\\b",
        "C:foo",
        "name:stream",
        "CON.txt",
        "COM1",
        "LPT²",
        "trailing.",
        "trailing ",
        "bad\0name",
    ] {
        assert!(child_path(root, name).is_err(), "{name:?}");
    }
    assert_eq!(
        child_path(root, "résumé 2026.txt").unwrap(),
        root.join("résumé 2026.txt")
    );
    assert!(location("relative\\path").is_err());
    assert!(location("\\\\.\\PhysicalDrive0").is_err());
    assert!(location("\\\\?\\GLOBALROOT\\Device").is_err());
    assert!(location("C:\\Windows").is_ok());
    assert!(location("\\\\server\\share\\folder").is_ok());
}
#[test]
fn browse_create_rename_and_copy_preserve_existing_files() {
    let directory = Directory::new();
    let folder = child_path(&directory.0, "Subfolder").unwrap();
    Work::NewFolder(directory.0.clone(), folder.clone())
        .execute()
        .unwrap();
    let source = child_path(&directory.0, "résumé file.txt").unwrap();
    std::fs::write(&source, b"original").unwrap();
    let renamed = child_path(&directory.0, "renamed.txt").unwrap();
    Work::Rename(directory.0.clone(), source.clone(), renamed.clone())
        .execute()
        .unwrap();
    assert!(!source.exists());
    let destination = folder.join("renamed.txt");
    let Ok(ResultData::List { select, status, .. }) = Work::Transfer(
        folder.clone(),
        folder.clone(),
        vec![renamed.clone()],
        false,
        false,
    )
    .execute() else {
        panic!("Copying did not list the destination");
    };
    assert_eq!(status, "Copied 1 item.");
    assert_eq!(
        select,
        vec![destination.clone()],
        "Pasted items are selected"
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"original");
    std::fs::write(&destination, b"keep this").unwrap();
    let progress = Progress::default();
    assert!(copy_file(&renamed, &destination, &progress).is_err());
    assert!(move_item(&renamed, &destination, &progress).is_err());
    assert_eq!(std::fs::read(&destination).unwrap(), b"keep this");
    let Ok(ResultData::List { status, .. }) = Work::Transfer(
        directory.0.clone(),
        folder.clone(),
        vec![renamed.clone()],
        false,
        false,
    )
    .execute() else {
        panic!("A conflict must still list the folder");
    };
    assert_eq!(
        status,
        format!(
            "Nothing was copied. {} already has an item named renamed.txt.",
            folder.display()
        )
    );
    assert!(renamed.exists());
    let rows = entries(&directory.0).unwrap();
    assert!(rows[0].directory);
    assert_eq!(rows[1].name, "renamed.txt");
    let missing = directory.0.join("missing");
    let Err(error) = entries(&missing) else {
        panic!("A missing folder can't be listed");
    };
    assert_eq!(
        error.to_string(),
        format!(
            "Windows can't find {}. Check the spelling and try again.",
            missing.display()
        )
    );
    // A file's path lists its folder with the file selected.
    let Ok(ResultData::List { path, select, .. }) = Work::List(renamed.clone()).execute() else {
        panic!("A file's path must list its folder");
    };
    assert_eq!(path, directory.0);
    assert_eq!(select, vec![renamed.clone()]);
}
#[test]
fn moves_leave_items_in_place_and_refuse_a_folder_into_itself() {
    let directory = Directory::new();
    let folder = directory.0.join("folder");
    let inner = folder.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let file = directory.0.join("file.txt");
    std::fs::write(&file, b"data").unwrap();
    // Pasting cut items in their own folder does nothing, as in Explorer.
    let Ok(ResultData::List {
        status,
        clipboard,
        undo,
        ..
    }) = Work::Transfer(
        directory.0.clone(),
        directory.0.clone(),
        vec![file.clone()],
        true,
        true,
    )
    .execute()
    else {
        panic!("Pasting in place must list the folder");
    };
    assert_eq!(status, "");
    assert!(undo.is_empty(), "Nothing moved, so nothing can be undone");
    assert_eq!(clipboard, Some(Vec::new()));
    assert!(file.exists());
    let Ok(ResultData::List { status, .. }) = Work::Transfer(
        inner.clone(),
        inner.clone(),
        vec![folder.clone()],
        true,
        false,
    )
    .execute() else {
        panic!("A refused move must list the folder");
    };
    assert_eq!(
        status,
        "Nothing was moved. folder: A folder can't be moved into itself."
    );
    assert!(inner.exists());
}
#[test]
fn preview_is_bounded_and_supports_windows_text_encodings() {
    let directory = Directory::new();
    let path = directory.0.join("preview.txt");
    std::fs::write(&path, "Hello\n世界").unwrap();
    assert_eq!(preview(&path).unwrap(), "Hello\r\n世界");
    let bytes: Vec<_> = [0xff, 0xfe]
        .into_iter()
        .chain("Hello\r\n世界".encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(preview(&path).unwrap(), "Hello\r\n世界");
    std::fs::write(&path, b"binary\0content").unwrap();
    assert_eq!(
        preview(&path).unwrap_err().to_string(),
        "preview.txt isn't a text file, so it can't be previewed."
    );
    // Text that isn't UTF-8 is read in the ANSI code page, as Notepad reads it.
    std::fs::write(&path, b"caf\xe9").unwrap();
    assert_eq!(preview(&path).unwrap().chars().count(), 4);
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(MAX_PREVIEW + 1).unwrap();
    drop(file);
    assert!(preview(&path).is_err());
}
#[test]
fn junctions_list_as_folders() {
    let directory = Directory::new();
    let target = directory.0.join("target");
    std::fs::create_dir(&target).unwrap();
    let link = directory.0.join("link");
    let result = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .unwrap();
    assert!(result.status.success());
    let rows = entries(&directory.0).unwrap();
    let junction = rows.iter().find(|row| row.path == link).unwrap();
    assert!(junction.directory);
    assert_eq!(junction.size, None);
}
#[test]
fn messages_drop_error_codes_and_count_items() {
    let error = anyhow::Error::from(windows::core::Error::from_hresult(windows::core::HRESULT(
        0x8007_0005_u32 as i32,
    )));
    assert_eq!(error_code(&error), Some(5));
    assert!(!plain(&error).contains("0x"), "{}", plain(&error));
    let error = std::io::Error::from_raw_os_error(5);
    assert_eq!(plain(&error), "Access is denied.");
    assert_eq!(
        plain("Kept (as typed) (0x8007)"),
        "Kept (as typed) (0x8007)"
    );
    assert_eq!(count(1, "item", "items"), "1 item");
    assert_eq!(count(0, "item", "items"), "0 items");
    assert_eq!(thousands(999), "999");
    assert_eq!(
        thousands(1_234_567).replace(['.', ' ', '\u{a0}'], ","),
        "1,234,567"
    );
}
#[test]
fn this_pc_lists_folders_then_drives_by_letter() {
    let entry = |name: &str, path: &str| Entry {
        path: PathBuf::from(path),
        name: name.into(),
        directory: true,
        size: None,
        modified: 0,
        hidden: false,
        kind: String::new(),
        icon: 0,
    };
    let mut rows = vec![
        entry("virtio-win (E:)", "E:\\"),
        entry("Windows (C:)", "C:\\"),
        entry("Videos", "C:\\Users\\Public\\Videos"),
        entry("Archive (D:)", "D:\\"),
        entry("Desktop", "C:\\Users\\Public\\Desktop"),
    ];
    sort_entries(&mut rows, 0, false);
    let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Desktop",
            "Videos",
            "Windows (C:)",
            "Archive (D:)",
            "virtio-win (E:)"
        ]
    );
}
