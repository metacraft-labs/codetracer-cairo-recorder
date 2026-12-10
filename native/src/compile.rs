//! Cairo source -> Sierra program with the debug info the tracer needs.

use std::path::{Path, PathBuf};

use cairo_lang_compiler::db::RootDatabase;
use cairo_lang_compiler::diagnostics::DiagnosticsReporter;
use cairo_lang_compiler::project::setup_project;
use cairo_lang_compiler::CompilerConfig;
use cairo_lang_filesystem::db::init_dev_corelib;
use cairo_lang_filesystem::ids::CrateInput;
use cairo_lang_lowering::optimizations::config::Optimizations;
use cairo_lang_sierra::program::Program;
use eyre::{eyre, Result};

use crate::debug_info::SierraSourceMap;

/// A compiled program and its Sierra-to-Cairo maps.
pub struct CompiledProgram {
    pub program: Program,
    pub source_map: SierraSourceMap,
    /// The user's source file, exactly as the compiler names it in the debug
    /// info (the maps also name corelib files).
    pub user_file: PathBuf,
}

/// Find the corelib: `CAIRO_CORELIB_DIR`, else the recorder's `../corelib`
/// (what `scripts/fetch-cairo-corelib.sh` produces). Accepts either the
/// corelib directory or its `src`.
pub fn find_corelib() -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = match std::env::var_os("CAIRO_CORELIB_DIR") {
        Some(dir) => vec![PathBuf::from(dir)],
        None => vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("../corelib")],
    };
    for dir in candidates {
        let src = if dir.join("src/lib.cairo").is_file() {
            dir.join("src")
        } else {
            dir.clone()
        };
        if src.join("lib.cairo").is_file() {
            return Ok(src);
        }
    }
    Err(eyre!(
        "Cairo corelib not found: set CAIRO_CORELIB_DIR or run scripts/fetch-cairo-corelib.sh \
         in the recorder checkout"
    ))
}

/// Compile one Cairo file as a debug build: optimisations off, which means no
/// inlining (cairo-debugger's requirement: the Sierra-variable to
/// Cairo-variable map is computed per Sierra function, so an inlined user
/// function would lose its frame and its variables' names) and no constant
/// folding (a folded `let` leaves no statement to step on and no variable to
/// show).
pub fn compile_cairo_file(source: &Path) -> Result<CompiledProgram> {
    let source = source
        .canonicalize()
        .map_err(|e| eyre!("cannot read {}: {e}", source.display()))?;
    let corelib = find_corelib()?;

    let mut db = RootDatabase::builder()
        .with_optimizations(Optimizations::Disabled)
        .build()
        .map_err(|e| eyre!("cannot build the compiler database: {e}"))?;
    init_dev_corelib(&mut db, corelib);
    let crates = setup_project(&mut db, &source)
        .map_err(|e| eyre!("cannot set up {}: {e}", source.display()))?;
    let crate_ids = CrateInput::into_crate_ids(&db, crates);

    let artifact = cairo_lang_compiler::compile_prepared_db_program_artifact(
        &db,
        crate_ids,
        CompilerConfig {
            // Errors fail the compilation; warnings (an unused variable) are
            // printed and do not.
            diagnostics_reporter: DiagnosticsReporter::stderr().allow_warnings(),
            replace_ids: true,
            add_statements_code_locations: true,
            add_functions_debug_info: true,
            ..CompilerConfig::default()
        },
    )
    .map_err(|e| eyre!("Cairo compilation failed: {e}"))?;

    let debug_info = artifact
        .debug_info
        .ok_or_else(|| eyre!("the compiler returned no debug info"))?;
    let source_map = SierraSourceMap::from_annotations(&debug_info.annotations)?;

    Ok(CompiledProgram {
        program: artifact.program,
        source_map,
        user_file: source,
    })
}
