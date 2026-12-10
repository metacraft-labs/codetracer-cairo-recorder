//! Cairo Native's `with-trace-dump` output, mapped to Cairo source, read back
//! from the CTFS recording through `ct-print`.

mod common;

use codetracer_cairo_native::{record, Backend};
use common::*;

/// Collapse consecutive repeats: the line sequence a user steps through.
fn distinct_lines(doc: &serde_json::Value) -> Vec<i64> {
    let mut lines: Vec<i64> = step_positions(doc).into_iter().map(|(l, _)| l).collect();
    lines.dedup();
    lines
}

#[test]
fn test_cairo_native_trace_dump() {
    // --- flow_test: straight-line code in one callee ------------------------
    let tmp = tempfile::tempdir().unwrap();
    let conv = record(
        &recorder_program("flow_test.cairo"),
        tmp.path(),
        Backend::Native,
    )
    .expect("record flow_test with Cairo Native");
    assert!(
        conv.stats.statements > 0,
        "the trace dump recorded no statement"
    );
    // Every statement a user function ran maps to Cairo source, except the
    // two constants (10, 32) the debug build hoists to compute's start.
    assert_only_bookkeeping_unmapped(&conv.stats);
    assert_eq!(conv.stats.unmapped_user_statements, 2, "{:?}", conv.stats);
    assert_eq!(
        conv.stats.unmapped_libfuncs,
        std::collections::BTreeSet::from(["const_as_immediate".to_string()])
    );

    let doc = ct_print_full(&conv.ct_file);
    assert_eq!(
        call_sequence(&doc),
        // Sierra's own names: crate, then the file's module (a single-file
        // crate is a generated `lib.cairo` holding `mod flow_test;`).
        [
            "<toplevel>",
            "flow_test::flow_test::main",
            "flow_test::flow_test::compute"
        ]
    );
    // The root at main's declaration (10), main's call line, compute's body
    // top to bottom, back to the call line. Lines 2 and 3 (`let a = 10;`,
    // `let b = 32;`) compile to constants that the compiler materialises at
    // compute's start with no location, so no statement steps on them; their
    // values are visible from the first step on line 4.
    assert_eq!(distinct_lines(&doc), [10, 11, 4, 5, 6, 7, 11]);
    // Every step carries the column of the Cairo expression it is at.
    assert!(
        step_positions(&doc)
            .iter()
            .all(|(_, c)| c.is_some_and(|c| c >= 1)),
        "steps without a column: {:?}",
        step_positions(&doc)
    );

    // The values are the program's, read from the native code's own state.
    let values = final_values(&doc);
    let expected: std::collections::BTreeMap<String, i64> = [
        ("a", 10),
        ("b", 32),
        ("sum_val", 42),
        ("doubled", 84),
        ("final_result", 94),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(values, expected);
    // A variable shows only once it has been assigned: the first step on
    // line 4 (`let sum_val = a + b;`) runs before the addition, so `sum_val`
    // is not among its variables, while `a` and `b` are.
    let steps: Vec<&serde_json::Value> = events(&doc)
        .iter()
        .filter(|e| e["kind"] == "step")
        .collect();
    let names = |e: &serde_json::Value| -> Vec<String> {
        e["vars"]
            .as_array()
            .map(|vs| {
                vs.iter()
                    .map(|v| v["varname"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    let first_on_4 = steps
        .iter()
        .position(|e| e["line"] == 4)
        .expect("a step on line 4");
    for e in &steps[..=first_on_4] {
        assert!(
            !names(e).contains(&"sum_val".to_string()),
            "sum_val visible before it is assigned: {e}"
        );
    }
    assert!(names(steps[first_on_4]).contains(&"a".to_string()));
    assert!(names(steps[first_on_4]).contains(&"b".to_string()));
    let vars = step_vars(&doc);
    assert!(
        vars.iter().any(|(n, _)| n == "sum_val")
            && vars.iter().all(|(n, v)| n != "sum_val" || *v == Some(42)),
        "sum_val must appear, and only as 42: {vars:?}"
    );
    assert_no_repeated_positions(&doc);

    let returns = return_values(&doc);
    assert_eq!(
        tuple_ints(&returns[0]),
        [10, 32, 42, 84, 94],
        "compute's return"
    );
    assert_eq!(
        tuple_ints(&returns[1]),
        [10, 32, 42, 84, 94],
        "main's return"
    );

    // sierra-emu records the same program identically.
    let emu_dir = tempfile::tempdir().unwrap();
    let emu = record(
        &recorder_program("flow_test.cairo"),
        emu_dir.path(),
        Backend::SierraEmu,
    )
    .expect("record flow_test with sierra-emu");
    assert_eq!(emu.steps, conv.steps, "steps differ between backends");
    assert_eq!(emu.stats, conv.stats, "statistics differ between backends");
    assert_eq!(
        ct_print_full(&emu.ct_file),
        doc,
        "recordings differ between backends"
    );

    // --- nested_calls: a call tree three deep ---------------------------------
    let tmp = tempfile::tempdir().unwrap();
    let conv = record(
        &recorder_program("nested_calls_test.cairo"),
        tmp.path(),
        Backend::Native,
    )
    .expect("record nested_calls_test with Cairo Native");
    assert_only_bookkeeping_unmapped(&conv.stats);
    let doc = ct_print_full(&conv.ct_file);
    let m = |f: &str| format!("nested_calls_test::nested_calls_test::{f}");
    assert_eq!(
        call_sequence(&doc),
        [
            "<toplevel>".to_string(),
            m("main"),
            m("compute"),
            m("inner"),
            m("middle"),
            m("inner"),
            m("outer"),
            m("middle"),
            m("inner"),
        ]
    );
    let returns = return_values(&doc);
    let ints: Vec<Option<i64>> = returns[..6].iter().map(|r| r["i"].as_i64()).collect();
    // inner(1,2), inner(1,10), middle(1), inner(1,10), middle(1), outer(1)
    assert_eq!(
        ints,
        [Some(3), Some(11), Some(11), Some(11), Some(11), Some(111)]
    );
    assert_eq!(tuple_ints(&returns[6]), [1, 3, 11, 111], "compute's return");
    let values = final_values(&doc);
    assert_eq!(values.get("d"), Some(&111));
    assert_eq!(values.get("c"), Some(&11));
    // `p` is outer's parameter: parameters are named too.
    assert_eq!(values.get("p"), Some(&1));
}
