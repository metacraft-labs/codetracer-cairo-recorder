//! sierra-emu as a tracing backend: its public `VirtualMachine::step` is
//! enough to observe every statement, and the resulting recording matches
//! Cairo Native's.

mod common;

use std::sync::Arc;

use codetracer_cairo_native::backend::{find_function, run_native, run_sierra_emu_with_hook};
use codetracer_cairo_native::compile::compile_cairo_file;
use codetracer_cairo_native::ctfs::write_ctfs;
use codetracer_cairo_native::RECORDER_ID;
use common::*;
use sierra_emu::{ProgramTrace, StateDump};

#[test]
fn test_sierra_emu_tracing() {
    let source = recorder_program("loop_while_for_test.cairo");
    let compiled = compile_cairo_file(&source).expect("compile");
    let entry = find_function(&compiled.program, "main").unwrap().clone();
    let program = Arc::new(compiled.program.clone());

    // 1. The per-statement hook sees every statement Cairo Native ran, with
    //    the same state: two independent executions, one interpreted and one
    //    compiled, agree statement for statement.
    let native = run_native(&compiled.program, &entry.id, false).expect("run native");
    let mut hooked = ProgramTrace::new();
    let mut calls = 0u64;
    let n = run_sierra_emu_with_hook(&program, &entry, |idx, state| {
        calls += 1;
        hooked.push(StateDump::new(idx, state.clone()));
    });
    assert_eq!(n, calls);
    assert!(n > 0);
    assert_eq!(
        hooked, native.trace,
        "the hook must observe every statement Cairo Native ran, and its state"
    );

    // 2. The hooked trace converts to a source-level recording.
    let tmp = tempfile::tempdir().unwrap();
    let emu = write_ctfs(
        &compiled,
        &entry,
        &hooked,
        &tmp.path().join("emu"),
        RECORDER_ID,
    )
    .expect("convert the sierra-emu trace");
    assert_only_bookkeeping_unmapped(&emu.stats);
    let doc = ct_print_full(&emu.ct_file);

    // A `while` loop is a recursive Sierra function: one call per iteration
    // plus the call that finds the condition false.
    let calls = call_sequence(&doc);
    // Names are Sierra's: crate, file module, function; a loop's function is
    // its enclosing function's name with a span suffix (`loop_three[83-148]`).
    let count = |f: &str| {
        let f = format!("loop_while_for_test::loop_while_for_test::{f}");
        calls
            .iter()
            .filter(|c| **c == f || c.starts_with(&format!("{f}[")))
            .count()
    };
    assert_eq!(count("main"), 1, "{calls:?}");
    assert_eq!(count("compute"), 1, "{calls:?}");
    assert_eq!(count("loop_three"), 1 + 4, "{calls:?}");
    assert_eq!(count("loop_double"), 1 + 3, "{calls:?}");

    // The loop body lines are stepped once per iteration.
    // A line is stepped once per expression on it (each column is its own
    // step), so count runs of the same line, not steps.
    let mut lines: Vec<i64> = step_positions(&doc).into_iter().map(|(l, _)| l).collect();
    lines.dedup();
    let body_three = lines.iter().filter(|l| **l == 5).count();
    let body_double = lines.iter().filter(|l| **l == 15).count();
    assert_eq!((body_three, body_double), (3, 2), "steps: {lines:?}");

    assert_no_repeated_positions(&doc);
    // Every variable here is a felt252 or a u32: never a wrapper enum, a
    // builtin or a struct.
    let kinds = step_var_kinds(&doc);
    assert!(!kinds.is_empty());
    assert!(
        kinds.iter().all(|(_, k)| k == "Int"),
        "non-Int variable values: {kinds:?}"
    );
    let values = final_values(&doc);
    assert_eq!(values.get("a"), Some(&3));
    assert_eq!(values.get("b"), Some(&20));
    assert_eq!(values.get("total"), Some(&23));

    // 3. The native trace converts to the same recording.
    let nat = write_ctfs(
        &compiled,
        &entry,
        &native.trace,
        &tmp.path().join("native"),
        RECORDER_ID,
    )
    .expect("convert the native trace");
    assert_eq!(nat.steps, emu.steps);
    assert_eq!(nat.stats, emu.stats);
    assert_eq!(
        events(&ct_print_full(&nat.ct_file)),
        events(&doc),
        "the recordings' events differ between backends"
    );
}
