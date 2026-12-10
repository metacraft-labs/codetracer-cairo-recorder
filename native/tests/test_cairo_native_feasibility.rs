//! Does Cairo Native keep enough debug information for source-level tracing?
//!
//! What it keeps, checked here on the compiled MLIR module and on the DWARF
//! line table of the object code LLVM emits from it: every location is
//! `program.sierra:<line>`, where `<line> - (types + libfuncs + 3)` is the
//! Sierra statement index. The compiler's debug info maps statement indices to
//! Cairo spans, so native code is mappable to Cairo source without changing
//! Cairo Native.
//!
//! What it does not keep: no Cairo file appears in those locations. Cairo
//! locations in the DWARF itself would need a change to Cairo Native.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashSet};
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

/// `(file, line)` of every row of an object file's DWARF line table, read with
/// the llvm-dwarfdump of the LLVM that Cairo Native was built against.
fn dwarf_line_rows(object: &[u8]) -> Vec<(String, usize)> {
    let prefix = std::env::var("MLIR_SYS_190_PREFIX").expect("MLIR_SYS_190_PREFIX is set");
    let dwarfdump = std::path::Path::new(&prefix).join("bin/llvm-dwarfdump");
    assert!(dwarfdump.exists(), "{} is required", dwarfdump.display());
    let dir = tempfile::tempdir().unwrap();
    let obj = dir.path().join("program.o");
    std::fs::write(&obj, object).unwrap();
    let out = std::process::Command::new(&dwarfdump)
        .arg("--debug-line")
        .arg(&obj)
        .output()
        .expect("run llvm-dwarfdump");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();

    // Each line table lists its files (`name: "<file>"`, indexed from 0 in
    // DWARF 5, from 1 before), then its rows: address, line, column, file, ...
    let mut rows = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut first_file_index = 1;
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with("debug_line[") {
            files.clear();
        } else if let Some(v) = t.strip_prefix("version: ") {
            first_file_index = if v.trim() == "5" { 0 } else { 1 };
        } else if let Some(name) = t.strip_prefix("name: \"") {
            files.push(name.trim_end_matches('"').to_string());
        } else if t.starts_with("0x") {
            let cols: Vec<&str> = t.split_whitespace().collect();
            let line: usize = cols[1].parse().expect("row line");
            let file: usize = cols[3].parse().expect("row file");
            let name = files
                .get(file - first_file_index)
                .unwrap_or_else(|| panic!("row names file {file}, table has {files:?}"));
            rows.push((name.clone(), line));
        }
    }
    rows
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
    // compute's statements run from its entry point to the next function's.
    let compute_start = compute.entry_point.0;
    let compute_end = program
        .funcs
        .iter()
        .map(|f| f.entry_point.0)
        .filter(|e| *e > compute_start)
        .min()
        .unwrap_or(program.statements.len());
    // Within compute, each id the debug info names holds that variable's
    // value in the native state, and nothing else.
    let expected = BTreeMap::from([("a", 1u64), ("b", 3), ("c", 11), ("d", 111)]);
    let mut seen: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for state in native
        .trace
        .states
        .iter()
        .filter(|s| (compute_start..compute_end).contains(&s.statement_idx.0))
    {
        for (var, name) in &info.variables {
            if let Some(value) = state.items.get(var) {
                let felt = match value {
                    sierra_emu::Value::Felt(f) => f.to_string(),
                    other => panic!("`{name}` (var {var}) is not a felt252: {other:?}"),
                };
                seen.entry(name.as_str()).or_default().insert(felt);
            }
        }
    }
    let expected: BTreeMap<&str, BTreeSet<String>> = expected
        .into_iter()
        .map(|(n, v)| (n, BTreeSet::from([v.to_string()])))
        .collect();
    assert_eq!(
        seen, expected,
        "values the native state holds under compute's named variable ids"
    );

    // --- 4. The same holds for the DWARF of native object code -------------
    // The module compiled without optimisation, its line table read by LLVM's
    // own llvm-dwarfdump: one file, `program.sierra`, and every line a Sierra
    // statement's, which composes with the compiler's map to the same Cairo
    // lines as above.
    let object = native.object_file.as_ref().expect("object kept");
    let rows = dwarf_line_rows(object);
    let dwarf_files: BTreeSet<String> = rows.iter().map(|r| r.0.clone()).collect();
    assert_eq!(dwarf_files, BTreeSet::from(["program.sierra".to_string()]));
    let mut dwarf_statements = BTreeSet::new();
    let mut dwarf_user_lines = BTreeSet::new();
    for (_, line) in &rows {
        if *line == 0 {
            continue; // LLVM's "no source line" row
        }
        let idx = line
            .checked_sub(start)
            .filter(|i| *i < program.statements.len())
            .unwrap_or_else(|| panic!("DWARF line {line} is not a Sierra statement's"));
        dwarf_statements.insert(idx);
        if let Some(loc) = compiled.source_map.user_location(idx, &compiled.user_file) {
            dwarf_user_lines.insert(loc.span.start.line + 1);
        }
    }
    // Unoptimised, every statement of the program keeps a row.
    assert_eq!(
        dwarf_statements,
        (0..program.statements.len()).collect::<BTreeSet<_>>(),
        "Sierra statements with a DWARF row"
    );
    assert_eq!(
        dwarf_user_lines, user_lines,
        "Cairo lines reachable through the DWARF"
    );

    // --- 5. The native state is the reference interpreter's, exactly -------
    let emu = run_sierra_emu(&Arc::new(program.clone()), &entry);
    assert_eq!(native.trace, emu);
}
