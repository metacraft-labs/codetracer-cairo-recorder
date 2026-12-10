//! Does Cairo Native keep enough debug information for source-level tracing?
//!
//! What it keeps, checked here on the compiled MLIR module: every operation's
//! location is `program.sierra:<line>`, where `<line>` is the statement's line
//! in the Sierra program text. That is a bijection with Sierra statement
//! indices, and the compiler's debug info maps those to Cairo spans, so native
//! code (and its DWARF, which LLVM derives from these locations) is mappable to
//! Cairo source without changing Cairo Native.
//!
//! What it does not keep: no Cairo file appears in those locations. Cairo
//! locations in the DWARF itself would need a change to Cairo Native.

mod common;

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use cairo_lang_sierra::program::Program;
use codetracer_cairo_native::backend::{find_function, run_native, run_sierra_emu};
use codetracer_cairo_native::compile::compile_cairo_file;
use common::*;

/// `(file, line)` of every `loc("file":line:col)` in printed MLIR.
fn mlir_file_locations(mlir: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut rest = mlir;
    while let Some(i) = rest.find("loc(\"") {
        rest = &rest[i + 5..];
        let Some(end) = rest.find('"') else { break };
        let file = rest[..end].to_string();
        let after = &rest[end + 1..];
        if let Some(nums) = after.strip_prefix(':') {
            let line: String = nums.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(line) = line.parse() {
                out.push((file, line));
            }
        }
        rest = after;
    }
    out
}

/// The location line Cairo Native gives statement 0: it numbers statements
/// as if the Sierra text were the type declarations, a blank line, the libfunc
/// declarations, a blank line, then one statement per line
/// (`compiler.rs`: `num_types + n_libfuncs + 1 + idx`). So `line - this`
/// is the statement index. (The text cairo-lang 2.17 prints also has an
/// `F<n>:` label line before each function, so `NATIVE_DEBUG_DUMP`'s
/// `program.sierra` drifts from these lines; the index decoding does not.)
fn first_statement_line(program: &Program) -> usize {
    (program.type_declarations.len() + 1) + (program.libfunc_declarations.len() + 1) + 1
}

#[test]
fn test_cairo_native_feasibility() {
    let source = recorder_program("nested_calls_test.cairo");
    let compiled = compile_cairo_file(&source).expect("compile");
    let program = &compiled.program;
    let entry = find_function(program, "main").unwrap().clone();

    let native = run_native(program, &entry.id, true).expect("run native");
    let mlir = native.mlir_with_locations.as_ref().expect("MLIR kept");

    // --- 1. Native code's locations identify Sierra statements -------------
    let locs = mlir_file_locations(mlir);
    let files: BTreeSet<&str> = locs.iter().map(|(f, _)| f.as_str()).collect();
    // Positive control: the scan finds locations at all, and they are Sierra.
    assert!(
        locs.len() > program.statements.len(),
        "too few MLIR locations: {}",
        locs.len()
    );
    // The gap: no Cairo file is named anywhere in native debug info.
    assert_eq!(
        files,
        BTreeSet::from(["program.sierra"]),
        "MLIR location files"
    );

    let start = first_statement_line(program);
    let located: HashSet<usize> = locs
        .iter()
        .filter_map(|(_, line)| line.checked_sub(start))
        .filter(|idx| *idx < program.statements.len())
        .collect();
    let executed: HashSet<usize> = native
        .trace
        .states
        .iter()
        .map(|s| s.statement_idx.0)
        .collect();
    let missing: Vec<_> = executed.difference(&located).collect();
    assert!(
        missing.is_empty(),
        "executed statements without a native location: {missing:?}"
    );

    // --- 2. Composed with the compiler's map, they reach Cairo source -----
    // Every statement of a user function that native code ran, decoded from
    // its MLIR location line, has a Cairo location in the user's file.
    let user_fns: Vec<_> = program
        .funcs
        .iter()
        .filter(|f| {
            compiled
                .source_map
                .function(f.id.id)
                .is_some_and(|i| i.file == compiled.user_file)
        })
        .collect();
    assert_eq!(user_fns.len(), 5, "main, compute, inner, middle, outer");
    let mut user_lines = BTreeSet::new();
    for s in &native.trace.states {
        let idx = s.statement_idx.0;
        let in_user_fn = user_fns.iter().any(|f| {
            let end = program
                .funcs
                .iter()
                .map(|g| g.entry_point.0)
                .filter(|e| *e > f.entry_point.0)
                .min()
                .unwrap_or(program.statements.len());
            (f.entry_point.0..end).contains(&idx)
        });
        if !in_user_fn {
            continue;
        }
        match compiled.source_map.user_location(idx, &compiled.user_file) {
            Some(loc) => {
                user_lines.insert(loc.span.start.line + 1);
            }
            None => {
                let generic = match &program.statements[idx] {
                    cairo_lang_sierra::program::Statement::Invocation(inv) => program
                        .libfunc_declarations
                        .iter()
                        .find(|d| d.id == inv.libfunc_id)
                        .map(|d| d.long_id.generic_id.0.to_string())
                        .unwrap_or_default(),
                    cairo_lang_sierra::program::Statement::Return(_) => "return".into(),
                };
                assert!(
                    UNLOCATED_BY_DESIGN.contains(&generic.as_str()),
                    "statement {idx} ({generic}) of a user function has no Cairo location"
                );
            }
        }
    }
    // The lines with code: inner 2, middle 6, outer 10, compute 15-18, main
    // 22. Line 14 (`let a: felt252 = 1;`) has no statement of its own: the
    // constant is materialised at compute's start, with no location.
    assert_eq!(user_lines, BTreeSet::from([2, 6, 10, 15, 16, 17, 18, 22]));

    // --- 3. Variable identity survives: Sierra variable ids name Cairo
    //        variables, and native state uses the same ids --------------------
    let compute = user_fns
        .iter()
        .find(|f| {
            f.id.debug_name.as_deref() == Some("nested_calls_test::nested_calls_test::compute")
        })
        .unwrap();
    let info = compiled.source_map.function(compute.id.id).unwrap();
    let names: BTreeSet<&str> = info.variables.values().map(String::as_str).collect();
    assert_eq!(names, BTreeSet::from(["a", "b", "c", "d"]));
    let native_ids: HashSet<u64> = native
        .trace
        .states
        .iter()
        .flat_map(|s| s.items.keys().copied())
        .collect();
    for (var, name) in &info.variables {
        assert!(
            native_ids.contains(var),
            "Sierra variable {var} (`{name}`) never appears in the native state"
        );
    }

    // --- 4. The native state is the reference interpreter's, exactly -------
    let emu = run_sierra_emu(&Arc::new(program.clone()), &entry);
    assert_eq!(native.trace, emu);
}
