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

struct Frame<'a> {
    function: FunctionId,
    user: bool,
    last_position: Option<(usize, usize)>,
    /// The last value each named Cairo variable of the frame held. Sierra
    /// consumes a variable's last copy where it is last used (a tuple
    /// construction, a call), but the Cairo variable keeps its value until
    /// the frame ends: a `let` is immutable, and a `mut` reassignment is a
    /// new Sierra variable with the same name.
    locals: BTreeMap<&'a str, (u64, &'a Value)>,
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

/// The ids of the program's `PanicResult` types. A value's type is looked up
/// by id: type ids compare by number only, and Cairo Native's trace dump
/// builds them without the debug names that sierra-emu's carry.
fn panic_result_types(program: &Program) -> std::collections::HashSet<u64> {
    program
        .type_declarations
        .iter()
        .filter(|d| {
            d.id.debug_name
                .as_ref()
                .is_some_and(|n| n.starts_with("core::panics::PanicResult"))
        })
        .map(|d| d.id.id)
        .collect()
}

fn is_panic_result(value: &Value, panic_types: &std::collections::HashSet<u64>) -> bool {
    matches!(value, Value::Enum { self_ty, .. } if panic_types.contains(&self_ty.id))
}

/// The value a successful panicking function returned: `PanicResult::Ok`'s
/// payload, a one-field struct unwrapped. A panic (`Err`) stays as it is.
fn unwrap_ok<'v>(value: &'v Value, panic_types: &std::collections::HashSet<u64>) -> &'v Value {
    match value {
        Value::Enum {
            index: 0, payload, ..
        } if is_panic_result(value, panic_types) => match &**payload {
            Value::Struct(fields) if fields.len() == 1 => &fields[0],
            other => other,
        },
        other => other,
    }
}

/// `(function id, variable id)` of every Sierra variable that has a builtin
/// type, from the functions' parameters and the libfuncs' result signatures.
fn builtin_variables(
    program: &Program,
    registry: &ProgramRegistry<CoreType, CoreLibfunc>,
) -> Result<std::collections::HashSet<(u64, u64)>> {
    let mut entries: Vec<(usize, u64)> = program
        .funcs
        .iter()
        .map(|f| (f.entry_point.0, f.id.id))
        .collect();
    entries.sort();
    let mut out = std::collections::HashSet::new();
    for f in &program.funcs {
        for p in &f.params {
            if is_builtin(registry, &p.ty) {
                out.insert((f.id.id, p.id.id));
            }
        }
    }
    for (k, (start, fid)) in entries.iter().enumerate() {
        let end = entries
            .get(k + 1)
            .map(|e| e.0)
            .unwrap_or(program.statements.len());
        for st in &program.statements[*start..end] {
            let Statement::Invocation(inv) = st else {
                continue;
            };
            let libfunc = registry
                .get_libfunc(&inv.libfunc_id)
                .map_err(|e| eyre!("libfunc {}: {e}", inv.libfunc_id))?;
            let signatures =
                cairo_lang_sierra::extensions::ConcreteLibfunc::branch_signatures(libfunc);
            for (branch, sig) in inv.branches.iter().zip(signatures) {
                for (var, out_var) in branch.results.iter().zip(&sig.vars) {
                    if is_builtin(registry, &out_var.ty) {
                        out.insert((*fid, var.id));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Whether `f` is a function the compiler generated for a loop: it is named
/// after the enclosing function with the loop's span, `name[start-end]`.
fn is_loop_function(f: &FunctionId) -> bool {
    let Some(name) = f.debug_name.as_deref() else {
        return false;
    };
    let Some(span) = name.strip_suffix(']').and_then(|n| n.rsplit_once('[')) else {
        return false;
    };
    span.1.split_once('-').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
    })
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

    // function_call<F> / coupon_call<F> libfuncs -> F (both run F's body and
    // return to the next statement); every libfunc -> its generic name.
    let mut call_targets: HashMap<u64, FunctionId> = HashMap::new();
    let mut libfunc_generic: HashMap<u64, String> = HashMap::new();
    for decl in &program.libfunc_declarations {
        libfunc_generic.insert(decl.id.id, decl.long_id.generic_id.0.to_string());
        if matches!(
            decl.long_id.generic_id.0.as_str(),
            "function_call" | "coupon_call"
        ) {
            if let Some(GenericArg::UserFunc(f)) = decl.long_id.generic_args.first() {
                call_targets.insert(decl.id.id, f.clone());
            }
        }
    }
    let functions: HashMap<u64, &Function> = program.funcs.iter().map(|f| (f.id.id, f)).collect();
    let builtin_vars = builtin_variables(program, &registry)?;
    let panic_types = panic_result_types(program);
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
    let source_lines: Vec<&str> = source_text.split('\n').collect();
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
            locals: BTreeMap::new(),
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
            // The live variables that hold a named Cairo variable; when
            // several Sierra copies of one variable are live, the newest
            // (highest id) wins. A `PanicResult` is never shown: it is the
            // not yet unwrapped result of a panicking operation (`i + 1` on
            // a u32), which the compiler attributes to the variable being
            // assigned, not a value of it. Implicits (gas, range check, ...)
            // are results of the call that assigns the variable too, and are
            // attributed to it.
            if let Some(info) = map.function(frame.function.id) {
                let mut live: BTreeMap<&str, (u64, &Value)> = BTreeMap::new();
                for (var, value) in &state.items {
                    if is_panic_result(value, &panic_types)
                        || builtin_vars.contains(&(frame.function.id, *var))
                    {
                        continue;
                    }
                    if let Some(name) = info.variables.get(var) {
                        let e = live.entry(name.as_str()).or_insert((*var, value));
                        if *var > e.0 {
                            *e = (*var, value);
                        }
                    }
                }
                frame.locals.extend(live);
            }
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
                    // The compiler counts columns in characters; the writer's
                    // line table is in bytes.
                    let line_text = source_lines.get(loc.span.start.line).copied().unwrap_or("");
                    let byte_col: usize = line_text
                        .chars()
                        .take(loc.span.start.col)
                        .map(char::len_utf8)
                        .sum();
                    let pos = (loc.span.start.line + 1, byte_col + 1);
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
                        for (name, (_, value)) in &frame.locals {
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
                            values.push(to_value_record(w, &mut types, unwrap_ok(v, &panic_types)));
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
                // Back from a user function, the call line is stepped
                // again; a corelib call was never left, as far as steps go.
                if frame.user {
                    if let Some(caller) = frames.last_mut() {
                        caller.last_position = None;
                        // A loop is a function of the variables it captures,
                        // under their own names, and returns their final
                        // values; the debug info names none of the values it
                        // returns in the caller. So the loop frame's values
                        // are the caller's from here on.
                        if is_loop_function(&frame.function) {
                            for (name, value) in caller.locals.iter_mut() {
                                if let Some(v) = frame.locals.get(name) {
                                    *value = *v;
                                }
                            }
                        }
                    }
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
