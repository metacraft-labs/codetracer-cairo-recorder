//! The two execution backends. Both report, for every executed Sierra
//! statement in order, the statement index and the values of the Sierra
//! variables live in the current frame just before it ran
//! ([`sierra_emu::ProgramTrace`]).
//!
//! * [`run_native`]: Cairo Native compiles the program through MLIR/LLVM, with
//!   its `with-trace-dump` feature inserting a call before every statement that
//!   copies the live variables into a process-global trace.
//! * [`run_sierra_emu`]: sierra-emu interprets the Sierra program; its public
//!   `VirtualMachine::step` returns each statement's pre-state, so the tracer
//!   observes it one statement at a time with no change to sierra-emu.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cairo_lang_sierra::ids::{FunctionId, VarId};
use cairo_lang_sierra::program::{Function, Program, StatementIdx};
use cairo_lang_sierra::program_registry::ProgramRegistry;
use cairo_lang_utils::ordered_hash_map::OrderedHashMap;
use cairo_native::context::NativeContext;
use cairo_native::executor::JitNativeExecutor;
use cairo_native::metadata::trace_dump::trace_dump_runtime::{TraceDump, TRACE_DUMP};
use cairo_native::metadata::trace_dump::TraceBinding;
use cairo_native::OptLevel;
use eyre::{eyre, Result};
use melior::ir::operation::OperationPrintingFlags;
use sierra_emu::starknet::StubSyscallHandler;
use sierra_emu::{ProgramTrace, StateDump, Value, VirtualMachine};

/// Gas handed to the entry point by both backends (the value cairo-native's own
/// trace-dump test uses, so the two traces agree on the gas counter too).
pub const INITIAL_GAS: u64 = u64::MAX;

/// Find the entry function: the one whose debug name ends in `::<name>`.
pub fn find_function<'p>(program: &'p Program, name: &str) -> Result<&'p Function> {
    let suffix = format!("::{name}");
    program
        .funcs
        .iter()
        .find(|f| {
            f.id.debug_name
                .as_ref()
                .is_some_and(|n| n.ends_with(&suffix))
        })
        .ok_or_else(|| eyre!("no function `{name}` in the Sierra program"))
}

/// How long each phase of a native run took.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeTimings {
    /// Sierra -> MLIR (with the trace-dump calls inserted).
    pub compile: Duration,
    /// MLIR -> machine code (LLVM, JIT).
    pub jit: Duration,
    /// Execution, including the trace-dump callbacks.
    pub execute: Duration,
}

/// The result of a native run.
pub struct NativeRun {
    pub trace: ProgramTrace,
    pub timings: NativeTimings,
    /// The compiled MLIR module printed with its debug locations, when asked
    /// for (`keep_debug_info`).
    pub mlir_with_locations: Option<String>,
    /// The module compiled to an object file without optimisation, with the
    /// DWARF LLVM derives from those locations, when asked for
    /// (`keep_debug_info`).
    pub object_file: Option<Vec<u8>>,
}

static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);

fn holds_array(value: &Value) -> bool {
    match value {
        Value::Array { .. } => true,
        Value::Struct(fields) => fields.iter().any(holds_array),
        Value::Enum { payload, .. } => holds_array(payload),
        Value::FeltDict { data, .. } | Value::FeltDictEntry { data, .. } => {
            data.values().any(holds_array)
        }
        Value::IntRange { x, y } => holds_array(x) || holds_array(y),
        _ => false,
    }
}

/// Cairo Native 0.9.0-rc.6's trace dump crashes the process (SIGSEGV in its
/// `value_from_ptr`, while it reads the elements through `ArrayAbi::ptr`)
/// when a live variable is an array, or contains one; the root cause is not
/// pinned down. A sierra-emu run, whose trace equals the native one statement for statement,
/// shows beforehand whether any statement will have an array live; such a run
/// is refused instead of crashing the recorder.
fn refuse_native_arrays(program: &Program, entry: &FunctionId) -> Result<()> {
    let function = program
        .funcs
        .iter()
        .find(|f| f.id == *entry)
        .ok_or_else(|| eyre!("no function {entry}"))?;
    let mut array_at = None;
    run_sierra_emu_with_hook(&Arc::new(program.clone()), function, |idx, state| {
        if array_at.is_none() && state.values().any(holds_array) {
            array_at = Some(idx.0);
        }
    });
    match array_at {
        None => Ok(()),
        Some(idx) => Err(eyre!(
            "Cairo Native's trace dump cannot record this run: an array is live at Sierra \
             statement {idx}, and cairo-native 0.9.0-rc.6 crashes decoding arrays; \
             record it with the sierra-emu backend"
        )),
    }
}

/// Compile `program` with Cairo Native and run `entry` with the trace dump on.
/// Runs in which an array would be live are refused (see
/// [`refuse_native_arrays`]).
/// With `keep_debug_info`, also keep the module's printed MLIR locations and
/// an object file of it (for inspecting what debug info native code carries).
pub fn run_native(
    program: &Program,
    entry: &FunctionId,
    keep_debug_info: bool,
) -> Result<NativeRun> {
    refuse_native_arrays(program, entry)?;
    let registry = ProgramRegistry::new(program).map_err(|e| eyre!("registry: {e}"))?;

    let t0 = Instant::now();
    let context = NativeContext::new();
    let module = context
        .compile(program, false, Some(Default::default()), None)
        .map_err(|e| eyre!("cairo-native compile: {e}"))?;
    let compile = t0.elapsed();

    let (mlir_with_locations, object_file) = if keep_debug_info {
        let mlir = module
            .module()
            .as_operation()
            .to_string_with_flags(OperationPrintingFlags::new().enable_debug_info(true, false))
            .map_err(|e| eyre!("printing MLIR: {e}"))?;
        let object = cairo_native::module_to_object(module.module(), OptLevel::None, None)
            .map_err(|e| eyre!("cairo-native object emission: {e}"))?;
        (Some(mlir), Some(object))
    } else {
        (None, None)
    };

    let t1 = Instant::now();
    let executor = JitNativeExecutor::from_native_module(module, OptLevel::Default)
        .map_err(|e| eyre!("cairo-native JIT: {e}"))?;
    let jit = t1.elapsed();

    // The module reads its trace id from a global; the runtime appends to the
    // trace registered under that id. A missing global means cairo-native was
    // built without `with-trace-dump`, and the run would record nothing.
    let trace_id = NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed);
    let id_ptr = executor
        .find_symbol_ptr(TraceBinding::TraceId.symbol())
        .ok_or_else(|| eyre!("the native module has no trace-dump id: is with-trace-dump on?"))?;
    // SAFETY: the symbol is the module's `i64` trace-id global.
    unsafe { *id_ptr.cast::<u64>() = trace_id };
    TRACE_DUMP
        .lock()
        .map_err(|_| eyre!("trace-dump registry poisoned"))?
        .insert(trace_id, TraceDump::new(registry));

    let t2 = Instant::now();
    let result = executor.invoke_dynamic(entry, &[], Some(INITIAL_GAS));
    let execute = t2.elapsed();

    let dump = TRACE_DUMP
        .lock()
        .map_err(|_| eyre!("trace-dump registry poisoned"))?
        .remove(&trace_id)
        .ok_or_else(|| eyre!("trace dump {trace_id} vanished"))?;
    result.map_err(|e| eyre!("cairo-native execution: {e}"))?;

    Ok(NativeRun {
        trace: dump.trace,
        timings: NativeTimings {
            compile,
            jit,
            execute,
        },
        mlir_with_locations,
        object_file,
    })
}

/// Run `entry` in sierra-emu, calling `on_statement` with each statement's
/// index and pre-state as it executes. Returns the number of statements run.
pub fn run_sierra_emu_with_hook(
    program: &Arc<Program>,
    entry: &Function,
    mut on_statement: impl FnMut(StatementIdx, &OrderedHashMap<VarId, Value>),
) -> u64 {
    let mut vm = VirtualMachine::new(program.clone());
    vm.call_program(entry, INITIAL_GAS, std::iter::empty());
    let mut syscalls = StubSyscallHandler::default();
    let mut n = 0;
    while let Some((idx, state)) = vm.step(&mut syscalls) {
        on_statement(idx, &state);
        n += 1;
    }
    n
}

/// Run `entry` in sierra-emu and collect the trace.
pub fn run_sierra_emu(program: &Arc<Program>, entry: &Function) -> ProgramTrace {
    let mut trace = ProgramTrace::new();
    run_sierra_emu_with_hook(program, entry, |idx, state| {
        trace.push(StateDump::new(idx, state.clone()))
    });
    trace
}
