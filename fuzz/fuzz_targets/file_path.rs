//! The names of files the other end of a remote session sends
//! (`valid_path` in `crates/file-transfer/src/lib.rs`), which the receiver
//! creates under its staging folder.
//!
//! A path it accepts must stay inside that folder: every part a plain name,
//! one for each part sent, none of them able to climb out or start again
//! from a root.
#![no_main]

use std::path::{Component, Path};

use libfuzzer_sys::fuzz_target;
use meshrmm_file_transfer::fuzzing::valid_path;

fuzz_target!(|path: &str| {
    let Ok(relative) = valid_path(path) else {
        return;
    };
    assert!(
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
        "{path:?} became {relative:?}"
    );
    assert_eq!(
        relative.components().count(),
        path.split('/').count(),
        "{path:?} became {relative:?}"
    );
    let staging = Path::new("/staging/transfer");
    assert!(
        staging.join(&relative).starts_with(staging),
        "{path:?} leaves the staging folder"
    );
});
