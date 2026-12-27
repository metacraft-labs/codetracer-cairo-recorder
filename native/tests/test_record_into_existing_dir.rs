//! Recording a program into a directory that already holds its recording
//! replaces it, and the returned path is the rewritten container.

mod common;

use codetracer_cairo_native::{record, Backend};
use common::*;

#[test]
fn recording_twice_into_one_directory_rewrites_the_container() {
    let tmp = tempfile::tempdir().unwrap();
    let source = recorder_program("flow_test.cairo");
    let first = record(&source, tmp.path(), Backend::SierraEmu).expect("first recording");
    let second = record(&source, tmp.path(), Backend::SierraEmu).expect("second recording");
    assert_eq!(first.ct_file, second.ct_file);
    assert_eq!(first.stats, second.stats);
    let doc = ct_print_full(&second.ct_file);
    assert_eq!(
        call_sequence(&doc),
        [
            "<toplevel>",
            "flow_test::flow_test::main",
            "flow_test::flow_test::compute"
        ]
    );
    // A different program in the same directory is its own container.
    let other = record(
        &recorder_program("nested_calls_test.cairo"),
        tmp.path(),
        Backend::SierraEmu,
    )
    .expect("other program");
    assert_ne!(other.ct_file, second.ct_file);
}
