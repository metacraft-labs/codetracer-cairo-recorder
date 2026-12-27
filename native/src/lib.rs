//! Records Cairo programs executed by Cairo Native (its `with-trace-dump`
//! feature) or by sierra-emu, mapped to Cairo source through the compiler's
//! Sierra debug info, as CodeTracer CTFS recordings.

pub mod backend;
pub mod bench;
pub mod compile;
pub mod ctfs;
pub mod debug_info;

use std::path::Path;
use std::sync::Arc;

use eyre::Result;

pub const RECORDER_ID: &str = "codetracer-cairo-native";

/// Which engine runs the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Cairo Native (MLIR/LLVM, JIT) with its trace dump.
    Native,
    /// The sierra-emu interpreter.
    SierraEmu,
}

/// Compile `source`, run its `main` on `backend`, and write a CTFS recording
/// to `out_dir`.
pub fn record(source: &Path, out_dir: &Path, backend: Backend) -> Result<ctfs::Conversion> {
    let compiled = compile::compile_cairo_file(source)?;
    let entry = backend::find_function(&compiled.program, "main")?.clone();
    let trace = match backend {
        Backend::Native => backend::run_native(&compiled.program, &entry.id, false)?.trace,
        Backend::SierraEmu => backend::run_sierra_emu(&Arc::new(compiled.program.clone()), &entry),
    };
    ctfs::write_ctfs(&compiled, &entry, &trace, out_dir, RECORDER_ID)
}
