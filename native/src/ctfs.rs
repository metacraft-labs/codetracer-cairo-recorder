//! Statement trace -> CodeTracer CTFS, through the recorder's trace writer.
//!
//! The input is a [`ProgramTrace`]: one entry per executed Sierra statement,
//! with the statement index and the live Sierra variables before it ran. The
//! call structure is not in the trace; it is recovered from the Sierra program
//! itself: a statement that invokes `function_call<F>` is followed by `F`'s
//! entry statement, and a `return` statement ends the current frame. The
//! converter checks the first of these against the trace and refuses a trace
//! that disagrees, so a backend that drops or reorders statements fails loudly
//! rather than producing a plausible-looking call tree.
//!
//! Only the user's file is stepped through: frames of functions whose debug
//! info places them elsewhere (the corelib) are tracked for the call structure
//! but emit no steps, calls or returns.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use cairo_lang_sierra::extensions::core::{CoreLibfunc, CoreType, CoreTypeConcrete};
use cairo_lang_sierra::extensions::starknet::StarknetTypeConcrete;
use cairo_lang_sierra::ids::FunctionId;
use cairo_lang_sierra::program::{Function, GenericArg, Program, Statement, StatementIdx};
use cairo_lang_sierra::program_registry::ProgramRegistry;
use codetracer_trace_types::{Line, TypeKind, ValueRecord, NONE_VALUE};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{create_trace_writer, TraceEventsFileFormat};
use eyre::{eyre, Result};
use num_bigint::BigInt;
use sierra_emu::{ProgramTrace, Value};

use crate::compile::CompiledProgram;

/// What a conversion emitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConversionStats {
    /// Sierra statements in the input trace.
    pub statements: usize,
    /// Statements executed in user-file frames.
    pub user_statements: usize,
    /// User-frame statements with no location in the user file.
    pub unmapped_user_statements: usize,
    /// The generic libfuncs of those statements (`const_as_immediate`,
    /// `disable_ap_tracking`, ...): the compiler gives its bookkeeping and the
    /// constants it hoists to a function's start no location.
    pub unmapped_libfuncs: BTreeSet<String>,
    pub steps: usize,
    pub calls: usize,
    pub returns: usize,
    pub variables: usize,
}

/// One emitted step, for callers that check the mapping without decoding the
/// CTFS container (the CTFS itself is checked through `ct-print`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedStep {
    pub statement: usize,
    /// 1-based.
    pub line: usize,
    /// 1-based.
    pub column: usize,
    pub depth: usize,
}

/// The outcome of [`write_ctfs`].
#[derive(Clone, Debug, Default)]
pub struct Conversion {
    pub stats: ConversionStats,
    pub steps: Vec<MappedStep>,
    /// The `.ct` container written.
    pub ct_file: PathBuf,
}

struct Frame {
    function: FunctionId,
    user: bool,
    last_position: Option<(usize, usize)>,
}

/// Lazily registered type ids.
#[derive(Default)]
struct Types {
    ids: HashMap<(u8, String), codetracer_trace_types::TypeId>,
}

impl Types {
    fn get(
        &mut self,
        writer: &mut dyn TraceWriter,
        kind: TypeKind,
        name: &str,
    ) -> codetracer_trace_types::TypeId {
        let key = (kind as u8, name.to_string());
        *self
            .ids
            .entry(key)
            .or_insert_with(|| writer.ensure_type_id(kind, name))
    }
}

fn int_or_raw(
    writer: &mut dyn TraceWriter,
    types: &mut Types,
    type_name: &str,
    value: BigInt,
) -> ValueRecord {
    match i64::try_from(&value) {
        Ok(i) => ValueRecord::Int {
            i,
            type_id: types.get(writer, TypeKind::Int, type_name),
        },
        Err(_) => ValueRecord::Raw {
            r: value.to_string(),
            type_id: types.get(writer, TypeKind::Raw, type_name),
        },
    }
}

/// Convert a sierra-emu value. Scalars become `Int` (or `Raw` decimal text
/// when they do not fit an `i64`); structs and arrays keep their shape.
/// Sierra values carry no field names, so a struct becomes a `Tuple`.
fn to_value_record(writer: &mut dyn TraceWriter, types: &mut Types, value: &Value) -> ValueRecord {
    match value {
        Value::Felt(f) => int_or_raw(writer, types, "felt252", f.to_bigint()),
        Value::Bytes31(f) => int_or_raw(writer, types, "bytes31", f.to_bigint()),
        Value::U8(v) => int_or_raw(writer, types, "u8", (*v).into()),
        Value::U16(v) => int_or_raw(writer, types, "u16", (*v).into()),
        Value::U32(v) => int_or_raw(writer, types, "u32", (*v).into()),
        Value::U64(v) => int_or_raw(writer, types, "u64", (*v).into()),
        Value::U128(v) => int_or_raw(writer, types, "u128", (*v).into()),
        Value::I8(v) => int_or_raw(writer, types, "i8", (*v).into()),
        Value::I16(v) => int_or_raw(writer, types, "i16", (*v).into()),
        Value::I32(v) => int_or_raw(writer, types, "i32", (*v).into()),
        Value::I64(v) => int_or_raw(writer, types, "i64", (*v).into()),
        Value::I128(v) => int_or_raw(writer, types, "i128", (*v).into()),
        Value::BoundedInt { value, .. } => int_or_raw(writer, types, "BoundedInt", value.clone()),
        Value::U256(lo, hi) => {
            let v = (BigInt::from(*hi) << 128) + BigInt::from(*lo);
            int_or_raw(writer, types, "u256", v)
        }
        Value::Struct(fields) => {
            let elements = fields
                .iter()
                .map(|f| to_value_record(writer, types, f))
                .collect();
            ValueRecord::Tuple {
                elements,
                type_id: types.get(writer, TypeKind::Tuple, "struct"),
            }
        }
        Value::Array { data, .. } => {
            let elements = data
                .iter()
                .map(|f| to_value_record(writer, types, f))
                .collect();
            ValueRecord::Sequence {
                elements,
                is_slice: false,
                type_id: types.get(writer, TypeKind::Seq, "Array"),
            }
        }
        Value::Enum { index, payload, .. } => {
            let contents = Box::new(to_value_record(writer, types, payload));
            ValueRecord::Variant {
                discriminator: index.to_string(),
                contents,
                type_id: types.get(writer, TypeKind::Variant, "enum"),
            }
        }
        Value::Unit => NONE_VALUE,
        other => ValueRecord::Raw {
            r: format!("{other:?}"),
            type_id: types.get(writer, TypeKind::Raw, "sierra"),
        },
    }
}

fn is_builtin(
    registry: &ProgramRegistry<CoreType, CoreLibfunc>,
    ty: &cairo_lang_sierra::ids::ConcreteTypeId,
) -> bool {
    matches!(
        registry.get_type(ty),
        Ok(CoreTypeConcrete::GasBuiltin(_)
            | CoreTypeConcrete::RangeCheck(_)
            | CoreTypeConcrete::RangeCheck96(_)
            | CoreTypeConcrete::Bitwise(_)
            | CoreTypeConcrete::Pedersen(_)
            | CoreTypeConcrete::Poseidon(_)
            | CoreTypeConcrete::EcOp(_)
            | CoreTypeConcrete::SegmentArena(_)
            | CoreTypeConcrete::Starknet(StarknetTypeConcrete::System(_)))
    )
}

/// The `.ct` files in `dir`, with what identifies a write to each.
fn ct_files(dir: &Path) -> Result<Vec<(PathBuf, std::time::SystemTime, u64)>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if p.extension().is_some_and(|x| x == "ct") {
            let m = e.metadata()?;
            v.push((p, m.modified()?, m.len()));
        }
    }
    Ok(v)
}

/// Per-line byte lengths, as the recorder hands them to the writer.
fn line_lengths(source: &str) -> Vec<u32> {
    let bytes = source.as_bytes();
    let mut lengths = Vec::new();
    let mut start = 0;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            lengths.push((i - start) as u32);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        lengths.push((bytes.len() - start) as u32);
    }
    lengths
}

/// Write `trace` (a run of `entry` in `compiled.program`) as a CTFS recording
/// in `out_dir`.
pub fn write_ctfs(
    compiled: &CompiledProgram,
    entry: &Function,
    trace: &ProgramTrace,
    out_dir: &Path,
    recorder_id: &str,
) -> Result<Conversion> {
    let program: &Program = &compiled.program;
    let user_file = compiled.user_file.as_path();
    let map = &compiled.source_map;
    let registry: ProgramRegistry<CoreType, CoreLibfunc> =
        ProgramRegistry::new(program).map_err(|e| eyre!("registry: {e}"))?;

    // function_call<F> libfuncs -> F; every libfunc -> its generic name.
    let mut call_targets: HashMap<u64, FunctionId> = HashMap::new();
    let mut libfunc_generic: HashMap<u64, String> = HashMap::new();
    for decl in &program.libfunc_declarations {
        libfunc_generic.insert(decl.id.id, decl.long_id.generic_id.0.to_string());
        if decl.long_id.generic_id.0 == "function_call" {
            if let Some(GenericArg::UserFunc(f)) = decl.long_id.generic_args.first() {
                call_targets.insert(decl.id.id, f.clone());
            }
        }
    }
    let functions: HashMap<u64, &Function> = program.funcs.iter().map(|f| (f.id.id, f)).collect();
    let is_user = |f: &FunctionId| map.function(f.id).is_some_and(|i| i.file == user_file);
    let function_name = |f: &FunctionId| {
        f.debug_name
            .as_ref()
            .map(|n| n.to_string())
            .unwrap_or_else(|| format!("f{}", f.id))
    };
    let function_line = |f: &FunctionId| {
        map.function(f.id)
            .map(|i| i.span.start.line as i64 + 1)
            .unwrap_or(1)
    };

    std::fs::create_dir_all(out_dir)?;
    let before = ct_files(out_dir)?;
    let source_text = std::fs::read_to_string(user_file)?;
    let mut writer = create_trace_writer(
        &user_file.to_string_lossy(),
        &[],
        TraceEventsFileFormat::Ctfs,
    );
    let w: &mut dyn TraceWriter = &mut *writer;
    w.begin_writing_trace_events(&out_dir.join("trace.ctfs"))
        .map_err(|e| eyre!("{e}"))?;
    w.enable_column_aware_steps();
    w.register_path_with_line_lengths(user_file, &line_lengths(&source_text))
        .map_err(|e| eyre!("{e}"))?;
    // The call tree's root, at the entry function's declaration.
    w.start(user_file, Line(function_line(&entry.id)));

    let mut types = Types::default();
    let mut stats = ConversionStats {
        statements: trace.states.len(),
        ..Default::default()
    };
    let mut steps = Vec::new();
    let mut frames: Vec<Frame> = Vec::new();

    let enter = |w: &mut dyn TraceWriter,
                 frames: &mut Vec<Frame>,
                 stats: &mut ConversionStats,
                 f: &FunctionId| {
        let user = is_user(f);
        if user {
            let fid = w.ensure_function_id(&function_name(f), user_file, Line(function_line(f)));
            w.register_call(fid, vec![]);
            stats.calls += 1;
        }
        frames.push(Frame {
            function: f.clone(),
            user,
            last_position: None,
        });
    };

    enter(w, &mut frames, &mut stats, &entry.id);
    let states = &trace.states;
    for (i, state) in states.iter().enumerate() {
        let StatementIdx(idx) = state.statement_idx;
        let depth = frames.len();
        let frame = frames.last_mut().ok_or_else(|| {
            eyre!("statement {idx} (trace entry {i}) runs after the entry returned")
        })?;

        if frame.user {
            stats.user_statements += 1;
            match map.user_location(idx, user_file) {
                None => {
                    stats.unmapped_user_statements += 1;
                    let name = match &program.statements[idx] {
                        Statement::Invocation(inv) => libfunc_generic
                            .get(&inv.libfunc_id.id)
                            .cloned()
                            .unwrap_or_else(|| inv.libfunc_id.to_string()),
                        Statement::Return(_) => "return".to_string(),
                    };
                    stats.unmapped_libfuncs.insert(name);
                }
                Some(loc) => {
                    let pos = (loc.span.start.line + 1, loc.span.start.col + 1);
                    if frame.last_position != Some(pos) {
                        frame.last_position = Some(pos);
                        w.register_step_with_column(
                            user_file,
                            Line(pos.0 as i64),
                            Some(Line(pos.1 as i64)),
                        );
                        stats.steps += 1;
                        steps.push(MappedStep {
                            statement: idx,
                            line: pos.0,
                            column: pos.1,
                            depth,
                        });
                        // The live variables that hold a named Cairo
                        // variable; when several Sierra copies of one
                        // variable are live, the newest (highest id) wins.
                        if let Some(info) = map.function(frame.function.id) {
                            let mut named: BTreeMap<&str, (u64, &Value)> = BTreeMap::new();
                            for (var, value) in &state.items {
                                if let Some(name) = info.variables.get(var) {
                                    let e = named.entry(name.as_str()).or_insert((*var, value));
                                    if *var > e.0 {
                                        *e = (*var, value);
                                    }
                                }
                            }
                            for (name, (_, value)) in named {
                                if matches!(value, Value::Unit | Value::Uninitialized { .. }) {
                                    continue;
                                }
                                let record = to_value_record(w, &mut types, value);
                                w.register_variable_with_full_value(name, record);
                                stats.variables += 1;
                            }
                        }
                    }
                }
            }
        }

        match &program.statements[idx] {
            Statement::Invocation(inv) => {
                if let Some(callee) = call_targets.get(&inv.libfunc_id.id) {
                    let target = functions
                        .get(&callee.id)
                        .ok_or_else(|| eyre!("call to unknown function {callee}"))?;
                    match states.get(i + 1) {
                        Some(next) if next.statement_idx == target.entry_point => {}
                        other => {
                            return Err(eyre!(
                                "trace disagrees with the program: statement {idx} calls {callee} \
                                 (entry {}), but the next traced statement is {:?}",
                                target.entry_point.0,
                                other.map(|s| s.statement_idx.0)
                            ))
                        }
                    }
                    enter(w, &mut frames, &mut stats, callee);
                }
            }
            Statement::Return(ids) => {
                let frame = frames.pop().expect("frame checked above");
                if frame.user {
                    let func = functions
                        .get(&frame.function.id)
                        .ok_or_else(|| eyre!("unknown function {}", frame.function))?;
                    let mut values = Vec::new();
                    for (var, ty) in ids.iter().zip(&func.signature.ret_types) {
                        if is_builtin(&registry, ty) {
                            continue;
                        }
                        if let Some(v) = state.items.get(&var.id) {
                            values.push(to_value_record(w, &mut types, v));
                        }
                    }
                    let ret = match values.len() {
                        0 => NONE_VALUE,
                        1 => values.pop().expect("one value"),
                        _ => ValueRecord::Tuple {
                            elements: values,
                            type_id: types.get(w, TypeKind::Tuple, "returns"),
                        },
                    };
                    w.register_return(ret);
                    stats.returns += 1;
                }
                // Back in the caller: the call line is stepped again.
                if let Some(caller) = frames.last_mut() {
                    caller.last_position = None;
                }
            }
        }
    }
    if !frames.is_empty() {
        return Err(eyre!(
            "the trace ended with {} frame(s) still open: it is truncated",
            frames.len()
        ));
    }

    w.finish_writing_trace_events().map_err(|e| eyre!("{e}"))?;
    writer
        .write_meta_dat(recorder_id)
        .map_err(|e| eyre!("{e}"))?;
    writer.close().map_err(|e| eyre!("{e}"))?;

    // The writer names the `.ct` container itself (after the program); find
    // the one it wrote: new, or rewritten when recording into a directory that
    // already holds a recording of the same program.
    let new: Vec<PathBuf> = ct_files(out_dir)?
        .into_iter()
        .filter(|f| !before.contains(f))
        .map(|(p, _, _)| p)
        .collect();
    let [ct_file] = <[PathBuf; 1]>::try_from(new.clone()).map_err(|_| {
        eyre!(
            "expected the writer to add one .ct file to {}, found {new:?}",
            out_dir.display()
        )
    })?;

    Ok(Conversion {
        stats,
        steps,
        ct_file,
    })
}
