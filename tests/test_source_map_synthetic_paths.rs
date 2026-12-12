//! `read_line_lengths_for_path` never reads synthetic paths from disk.
//!
//! The StarkNet replay path names its trace `starknet-tx://<hash>` and
//! legacy markers look like `<stdin>`; neither is a file, so the per-line
//! table for them is always empty, even when a file happens to exist at
//! the same relative path.
//!
//! This binary holds a single test because it changes the process's
//! working directory, which would race with any other test in the same
//! process.

#![cfg(unix)]

use std::path::Path;

use codetracer_cairo_recorder::source_map::read_line_lengths_for_path;

#[test]
fn test_synthetic_paths_are_not_read_even_when_a_same_named_file_exists() {
    let dir = tempfile::tempdir().expect("tempdir");
    // `starknet-tx://0xabc` resolves to `starknet-tx:/0xabc` relative to
    // the working directory; `<stdin>` to a file of that name.
    std::fs::create_dir(dir.path().join("starknet-tx:")).expect("mkdir");
    std::fs::write(dir.path().join("starknet-tx:").join("0xabc"), "abc\n").expect("write");
    std::fs::write(dir.path().join("<stdin>"), "abcd\n").expect("write");
    std::env::set_current_dir(dir.path()).expect("chdir");

    // The files are really there: an ordinary relative path reads them.
    assert_eq!(
        read_line_lengths_for_path(Path::new("starknet-tx:/0xabc")),
        vec![3]
    );
    assert_eq!(read_line_lengths_for_path(Path::new("./<stdin>")), vec![4]);

    // The synthetic spellings are not read.
    assert!(read_line_lengths_for_path(Path::new("starknet-tx://0xabc")).is_empty());
    assert!(read_line_lengths_for_path(Path::new("<stdin>")).is_empty());
}
