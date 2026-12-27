//! Arrays and macro-only lines: sierra-emu records both; Cairo Native's trace
//! dump cannot decode arrays in 0.9.0-rc.6, so recording refuses such a run
//! instead of crashing.

mod common;

use std::path::Path;

use codetracer_cairo_native::{record, Backend};
use common::*;

fn program() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("test-programs/arrays_and_macros.cairo")
}

#[test]
fn sierra_emu_records_arrays_and_macro_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let conv = record(&program(), tmp.path(), Backend::SierraEmu).expect("record with sierra-emu");
    assert_only_bookkeeping_unmapped(&conv.stats);
    let doc = ct_print_full(&conv.ct_file);

    // `let arr = array![..];` (13) and `assert!(..);` (15) are macro calls;
    // their statements carry macro locations, and the user still steps there.
    let lines: Vec<i64> = step_positions(&doc).into_iter().map(|(l, _)| l).collect();
    for line in [13, 14, 15, 5, 6, 7] {
        assert!(
            lines.contains(&line),
            "line {line} never stepped: {lines:?}"
        );
    }
    assert_no_repeated_positions(&doc);

    // The array is a sequence of its elements.
    let arr = events(&doc)
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .find(|v| v["varname"] == "arr")
        .expect("`arr` is visible");
    assert_eq!(arr["value"]["kind"], "Sequence", "{arr}");
    let elements: Vec<i64> = arr["value"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["i"].as_i64().expect("Int element"))
        .collect();
    assert_eq!(elements, [3, 4, 5]);

    // Scalars are integers throughout: never the `PanicResult` wrapping a
    // call's result, nor a builtin such as the gas counter sharing a name.
    let kinds = step_var_kinds(&doc);
    for name in ["i", "sum", "s"] {
        let of_name: Vec<&String> = kinds
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, k)| k)
            .collect();
        assert!(!of_name.is_empty(), "`{name}` never visible");
        assert!(
            of_name.iter().all(|k| *k == "Int"),
            "`{name}` took non-Int kinds: {of_name:?}"
        );
    }
    let values = final_values(&doc);
    assert_eq!(values.get("sum"), Some(&12));
    assert_eq!(values.get("i"), Some(&3));
    assert_eq!(values.get("s"), Some(&12));

    // `total` and `main` return the sum itself, unwrapped from `PanicResult`.
    let m = |f: &str| format!("arrays_and_macros::arrays_and_macros::{f}");
    for function in [m("total"), m("main")] {
        let exit = events(&doc)
            .iter()
            .find(|e| e["kind"] == "call_exit" && e["function"] == function.as_str())
            .unwrap_or_else(|| panic!("no return from {function}"));
        let value = &exit["return_value"];
        assert_eq!(value["kind"], "Int", "{function} returned {value}");
        assert_eq!(value["i"], 12, "{function} returned {value}");
    }
}

#[test]
fn cairo_native_refuses_a_run_with_live_arrays() {
    let tmp = tempfile::tempdir().unwrap();
    let err = record(&program(), tmp.path(), Backend::Native)
        .expect_err("Cairo Native 0.9.0-rc.6 cannot dump arrays; recording must refuse");
    let message = format!("{err:#}");
    assert!(
        message.contains("array") && message.contains("sierra-emu"),
        "the refusal must name arrays and the backend that can record them: {message}"
    );
}
