//! Sierra-statement to Cairo-source mapping.
//!
//! The Cairo compiler can attach two maps to a Sierra program's debug info, as
//! JSON annotations (the same ones Scarb writes with
//! `unstable-add-statements-code-locations-debug-info` and
//! `unstable-add-functions-debug-info`):
//!
//! * `github.com/software-mansion/cairo-coverage` / `statements_code_locations`:
//!   for each Sierra statement index, the Cairo spans that produced it;
//! * `github.com/software-mansion-labs/cairo-debugger` / `functions_info`: for
//!   each Sierra function, its file and span, and which Sierra variables hold the
//!   value of which Cairo variable.
//!
//! Both are keyed by Sierra ids only, so they apply unchanged to any engine that
//! reports Sierra statement indices and variable ids: Cairo Native's trace dump
//! and sierra-emu both do.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cairo_lang_sierra::debug_info::Annotations;
use eyre::{eyre, Result};
use serde::Deserialize;

const COVERAGE_NAMESPACE: &str = "github.com/software-mansion/cairo-coverage";
const DEBUGGER_NAMESPACE: &str = "github.com/software-mansion-labs/cairo-debugger";

/// A 0-based position, as the compiler serialises it.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    pub line: usize,
    pub col: usize,
}

/// A span in a source file, 0-based, end excluded.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: Position,
    pub end: Position,
}

/// One Cairo location of a Sierra statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeLocation {
    pub file: PathBuf,
    pub span: Span,
    /// The span comes from a macro expansion or a generated file.
    pub is_macro: bool,
}

/// Debug info of one Sierra function.
#[derive(Clone, Debug)]
pub struct FunctionInfo {
    pub file: PathBuf,
    pub span: Span,
    /// Sierra variable id -> Cairo variable name.
    pub variables: HashMap<u64, String>,
}

/// The Sierra-to-Cairo maps of one program.
#[derive(Clone, Debug, Default)]
pub struct SierraSourceMap {
    statements: HashMap<usize, Vec<CodeLocation>>,
    functions: HashMap<u64, FunctionInfo>,
}

#[derive(Deserialize)]
struct SerializedFunctionInfo {
    function_file_path: String,
    function_code_span: Span,
    sierra_to_cairo_variable: HashMap<String, (String, Span)>,
}

impl SierraSourceMap {
    /// Read both maps from a program's annotations. A missing map is an error:
    /// without it there is nothing to trace at source level, and returning an
    /// empty map would make every caller's "no location" branch look normal.
    pub fn from_annotations(annotations: &Annotations) -> Result<Self> {
        let coverage = annotations
            .get(COVERAGE_NAMESPACE)
            .and_then(|v| v.get("statements_code_locations"))
            .ok_or_else(|| {
                eyre!("debug info has no statements_code_locations: compile with add_statements_code_locations")
            })?;
        let functions = annotations
            .get(DEBUGGER_NAMESPACE)
            .and_then(|v| v.get("functions_info"))
            .ok_or_else(|| {
                eyre!("debug info has no functions_info: compile with add_functions_debug_info")
            })?;

        let raw: HashMap<String, Vec<(String, Span, bool)>> =
            serde_json::from_value(coverage.clone())?;
        let mut statements = HashMap::with_capacity(raw.len());
        for (idx, locs) in raw {
            let idx: usize = idx
                .parse()
                .map_err(|e| eyre!("bad statement index {idx:?}: {e}"))?;
            let locs = locs
                .into_iter()
                .map(|(file, span, is_macro)| CodeLocation {
                    file: PathBuf::from(file),
                    span,
                    is_macro,
                })
                .collect();
            statements.insert(idx, locs);
        }

        let raw: HashMap<String, SerializedFunctionInfo> =
            serde_json::from_value(functions.clone())?;
        let mut funcs = HashMap::with_capacity(raw.len());
        for (fid, info) in raw {
            let fid: u64 = fid
                .parse()
                .map_err(|e| eyre!("bad function id {fid:?}: {e}"))?;
            let mut variables = HashMap::new();
            for (var, (name, _span)) in info.sierra_to_cairo_variable {
                let var: u64 = var
                    .parse()
                    .map_err(|e| eyre!("bad variable id {var:?}: {e}"))?;
                variables.insert(var, name);
            }
            funcs.insert(
                fid,
                FunctionInfo {
                    file: PathBuf::from(info.function_file_path),
                    span: info.function_code_span,
                    variables,
                },
            );
        }

        Ok(Self {
            statements,
            functions: funcs,
        })
    }

    /// All Cairo locations of a statement (innermost first, as the compiler
    /// records them).
    pub fn statement_locations(&self, idx: usize) -> &[CodeLocation] {
        self.statements.get(&idx).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The location a step at this statement is shown at: the innermost
    /// location that lies in `user_file`. Code expanded from a macro
    /// (`assert!`, `array!`, ...) is marked `is_macro` but already placed at
    /// the macro's call site in the user's file, so it steps on that line.
    /// `None` when the statement has no location in that file (corelib code,
    /// or compiler-generated statements).
    pub fn user_location(&self, idx: usize, user_file: &Path) -> Option<&CodeLocation> {
        self.statement_locations(idx)
            .iter()
            .find(|loc| loc.file == user_file)
    }

    pub fn function(&self, function_id: u64) -> Option<&FunctionInfo> {
        self.functions.get(&function_id)
    }

    pub fn statement_count(&self) -> usize {
        self.statements.len()
    }

    pub fn function_count(&self) -> usize {
        self.functions.len()
    }
}
