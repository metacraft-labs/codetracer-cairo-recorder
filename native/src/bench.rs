//! Native vs CASM vs sierra-emu tracing cost, on one program.
//!
//! Every backend runs the same Sierra program (compiled once, with the debug
//! info the tracer needs) and is timed per phase; each phase is the median of
//! `repetitions` runs. The figures are wall-clock times on the host that runs
//! the benchmark and only their ratios are meant to travel.
//!
//! * CASM: cairo-lang-runner's `SierraCasmRunner` (the recorder's executor)
//!   compiles Sierra to CASM, then runs it in cairo-vm, whose trace is always
//!   on, with the profiler mapping every CASM step to its Sierra statement.
//! * Native: Cairo Native compiles Sierra to MLIR (trace-dump calls inserted),
//!   JIT-compiles it, and runs it; the trace dump copies the live variables
//!   before every statement.
//! * sierra-emu: interprets the Sierra program, observing every statement.
//!
//! For Native and sierra-emu the CTFS conversion is timed as well.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cairo_lang_runner::{ProfilingInfoCollectionConfig, RunResultValue, SierraCasmRunner};
use cairo_lang_utils::ordered_hash_map::OrderedHashMap;
use eyre::{eyre, Result};

use crate::backend::{find_function, run_native, run_sierra_emu};
use crate::compile::compile_cairo_file;
use crate::ctfs::write_ctfs;

/// One timed phase.
#[derive(Clone, Debug)]
pub struct Phase {
    pub backend: &'static str,
    pub phase: &'static str,
    pub median: Duration,
}

/// The benchmark's result.
#[derive(Clone, Debug)]
pub struct BenchReport {
    pub program: String,
    pub repetitions: usize,
    pub sierra_statements_executed: usize,
    pub casm_steps: usize,
    pub phases: Vec<Phase>,
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

impl BenchReport {
    fn total(&self, backend: &str, exclude_compile: bool) -> Duration {
        self.phases
            .iter()
            .filter(|p| p.backend == backend)
            .filter(|p| !exclude_compile || !p.phase.contains("compile") && p.phase != "jit")
            .map(|p| p.median)
            .sum()
    }

    /// A plain-text table, with each backend's figures relative to CASM.
    pub fn to_text(&self) -> String {
        let mut s = format!(
            "program: {}\nrepetitions (median): {}\nSierra statements executed: {}\nCASM steps: {}\n\n",
            self.program, self.repetitions, self.sierra_statements_executed, self.casm_steps
        );
        s.push_str(&format!(
            "{:<12} {:<30} {:>12}\n",
            "backend", "phase", "median ms"
        ));
        for p in &self.phases {
            s.push_str(&format!(
                "{:<12} {:<30} {:>12.3}\n",
                p.backend,
                p.phase,
                p.median.as_secs_f64() * 1e3
            ));
        }
        let casm_all = self.total("casm", false).as_secs_f64();
        let casm_run = self.total("casm", true).as_secs_f64();
        s.push_str("\nrelative to CASM (x = backend time / CASM time)\n");
        for b in ["casm", "native", "sierra-emu"] {
            let all = self.total(b, false).as_secs_f64();
            let run = self.total(b, true).as_secs_f64();
            s.push_str(&format!(
                "{:<12} end-to-end {:>9.2}x   execute+trace(+convert) only {:>9.2}x\n",
                b,
                all / casm_all,
                run / casm_run
            ));
        }
        s
    }
}

/// Run the benchmark on `source`'s `main`.
pub fn bench(source: &Path, out_dir: &Path, repetitions: usize) -> Result<BenchReport> {
    if repetitions == 0 {
        return Err(eyre!("repetitions must be at least 1"));
    }
    let compiled = compile_cairo_file(source)?;
    let entry = find_function(&compiled.program, "main")?.clone();
    let program = Arc::new(compiled.program.clone());

    let mut casm_compile = Vec::new();
    let mut casm_run = Vec::new();
    let mut casm_steps = 0;
    let mut native_compile = Vec::new();
    let mut native_jit = Vec::new();
    let mut native_exec = Vec::new();
    let mut native_convert = Vec::new();
    let mut emu_exec = Vec::new();
    let mut emu_convert = Vec::new();
    let mut statements = 0;

    for rep in 0..repetitions {
        // CASM.
        let t = Instant::now();
        let runner = SierraCasmRunner::new(
            compiled.program.clone(),
            None,
            OrderedHashMap::default(),
            Some(ProfilingInfoCollectionConfig::default()),
        )
        .map_err(|e| eyre!("CASM runner: {e}"))?;
        casm_compile.push(t.elapsed());
        let t = Instant::now();
        let result = runner
            .run_function_with_starknet_context(&entry, vec![], None, Default::default())
            .map_err(|e| eyre!("CASM run: {e}"))?;
        casm_run.push(t.elapsed());
        if let RunResultValue::Panic(v) = &result.value {
            return Err(eyre!("CASM run panicked: {v:?}"));
        }
        if result.profiling_info.is_none() {
            return Err(eyre!("CASM run returned no per-statement profile"));
        }
        casm_steps = result.used_resources.basic_resources.n_steps;

        // Native.
        let run = run_native(&compiled.program, &entry.id, false)?;
        native_compile.push(run.timings.compile);
        native_jit.push(run.timings.jit);
        native_exec.push(run.timings.execute);
        statements = run.trace.states.len();
        let t = Instant::now();
        write_ctfs(
            &compiled,
            &entry,
            &run.trace,
            &out_dir.join(format!("native-{rep}")),
            crate::RECORDER_ID,
        )?;
        native_convert.push(t.elapsed());

        // sierra-emu.
        let t = Instant::now();
        let trace = run_sierra_emu(&program, &entry);
        emu_exec.push(t.elapsed());
        if trace.states.len() != statements {
            return Err(eyre!(
                "sierra-emu ran {} statements, Cairo Native {statements}",
                trace.states.len()
            ));
        }
        let t = Instant::now();
        write_ctfs(
            &compiled,
            &entry,
            &trace,
            &out_dir.join(format!("emu-{rep}")),
            crate::RECORDER_ID,
        )?;
        emu_convert.push(t.elapsed());
    }

    let p = |backend, phase, v| Phase {
        backend,
        phase,
        median: median(v),
    };
    Ok(BenchReport {
        program: source.display().to_string(),
        repetitions,
        sierra_statements_executed: statements,
        casm_steps,
        phases: vec![
            p("casm", "compile Sierra->CASM", casm_compile),
            p("casm", "execute+trace+map", casm_run),
            p("native", "compile Sierra->MLIR", native_compile),
            p("native", "jit", native_jit),
            p("native", "execute+trace-dump", native_exec),
            p("native", "convert to CTFS", native_convert),
            p("sierra-emu", "execute+trace", emu_exec),
            p("sierra-emu", "convert to CTFS", emu_convert),
        ],
    })
}
