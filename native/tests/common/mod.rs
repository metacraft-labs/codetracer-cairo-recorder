//! Helpers shared by the tests: program paths and reading a recording back
//! through `ct-print`, the trace-format's own reader.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// A program from the recorder's own test corpus.
pub fn recorder_program(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../test-programs/cairo")
        .join(name)
}

/// A program of this package.
pub fn native_program(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs")
        .join(name)
}

/// `ct-print` from the codetracer-trace-format-nim sibling. Its absence fails
/// the test: a recording nobody read back proves nothing.
pub fn ct_print() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "ct-print is required at {} (`nimble buildCtPrint` in the sibling); not skipping",
        p.display()
    );
    p
}

/// The recording decoded by `ct-print --full`.
pub fn ct_print_full(ct_file: &Path) -> Value {
    let out = Command::new(ct_print())
        .arg("--full")
        .arg(ct_file)
        .output()
        .expect("run ct-print");
    assert!(
        out.status.success(),
        "ct-print --full failed on {}: {}",
        ct_file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("ct-print --full emits JSON")
}

pub fn events(doc: &Value) -> &Vec<Value> {
    doc["events"].as_array().expect("events array")
}

/// Function names of the `call_entry` events, in order.
pub fn call_sequence(doc: &Value) -> Vec<String> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_entry.function")
                .to_string()
        })
        .collect()
}

/// `(line, column)` of every step, in order.
pub fn step_positions(doc: &Value) -> Vec<(i64, Option<i64>)> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "step")
        .map(|e| (e["line"].as_i64().expect("step.line"), e["column"].as_i64()))
        .collect()
}

/// Every `(name, Int value)` attached to steps, in order. Non-Int values are
/// returned as `None` so a test can tell "absent" from "of another kind".
pub fn step_vars(doc: &Value) -> Vec<(String, Option<i64>)> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .map(|v| {
            let name = v["varname"].as_str().expect("varname").to_string();
            let i = (v["value"]["kind"] == "Int")
                .then(|| v["value"]["i"].as_i64())
                .flatten();
            (name, i)
        })
        .collect()
}

/// Every `(name, value kind)` attached to steps, in order.
pub fn step_var_kinds(doc: &Value) -> Vec<(String, String)> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .map(|v| {
            (
                v["varname"].as_str().expect("varname").to_string(),
                v["value"]["kind"].as_str().expect("value.kind").to_string(),
            )
        })
        .collect()
}

/// Within a frame, no two consecutive steps sit at the same `(line, column)`:
/// a user who steps once must move. (A call or return between two steps
/// changes the frame, and the callee's first step or the caller's resumed
/// one may well sit where the last step did.)
pub fn assert_no_repeated_positions(doc: &Value) {
    let mut previous: Option<(i64, Option<i64>)> = None;
    let mut repeats = Vec::new();
    for (i, e) in events(doc).iter().enumerate() {
        match e["kind"].as_str() {
            Some("step") => {
                let here = (e["line"].as_i64().expect("step.line"), e["column"].as_i64());
                if previous == Some(here) {
                    repeats.push((i, here));
                }
                previous = Some(here);
            }
            Some("call_entry") | Some("call_exit") => previous = None,
            _ => {}
        }
    }
    assert!(
        repeats.is_empty(),
        "steps repeating the previous position (event index, position): {repeats:?}"
    );
}

/// The last value each variable took.
pub fn final_values(doc: &Value) -> std::collections::BTreeMap<String, i64> {
    let mut m = std::collections::BTreeMap::new();
    for (name, v) in step_vars(doc) {
        if let Some(v) = v {
            m.insert(name, v);
        }
    }
    m
}

/// `return_value` of each `call_exit`, in order.
pub fn return_values(doc: &Value) -> Vec<Value> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .map(|e| e["return_value"].clone())
        .collect()
}

/// The Int elements of a Tuple value (struct and multi-value returns).
pub fn tuple_ints(v: &Value) -> Vec<i64> {
    assert_eq!(v["kind"], "Tuple", "expected a Tuple, got {v}");
    v["elements"]
        .as_array()
        .expect("Tuple.elements")
        .iter()
        .map(|e| {
            e["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("expected Int element, got {e}"))
        })
        .collect()
}

/// The libfuncs the compiler emits with no Cairo location, so a statement of a
/// user function may legitimately map nowhere: frame bookkeeping, and the
/// constants a debug build materialises at the start of a function. A
/// statement of any other libfunc without a location is a mapping failure.
pub const UNLOCATED_BY_DESIGN: &[&str] = &[
    "const_as_immediate",
    "disable_ap_tracking",
    "alloc_local",
    "finalize_locals",
];

/// Assert that only compiler-generated statements went unmapped.
pub fn assert_only_bookkeeping_unmapped(stats: &codetracer_cairo_native::ctfs::ConversionStats) {
    let unexpected: Vec<&String> = stats
        .unmapped_libfuncs
        .iter()
        .filter(|l| !UNLOCATED_BY_DESIGN.contains(&l.as_str()))
        .collect();
    assert!(
        unexpected.is_empty(),
        "statements of {unexpected:?} executed in user functions have no Cairo location: {stats:?}"
    );
}
