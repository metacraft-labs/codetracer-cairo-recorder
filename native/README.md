# codetracer-cairo-native

Records Cairo programs as **Cairo Native** runs them (Sierra compiled to machine
code through MLIR/LLVM, as the Starknet sequencer can), or as the **sierra-emu**
interpreter runs them, and maps every executed Sierra statement to Cairo source.
The output is the same CTFS recording the recorder writes, through the same trace
writer.

```
cd native
cargo run --release -- record ../test-programs/cairo/flow_test.cairo -o out --backend native
cargo run --release -- record ../test-programs/cairo/flow_test.cairo -o out --backend sierra-emu
cargo run --release -- bench test-programs/fib_loops.cairo -o target/bench-out --repetitions 5
```

## Why a separate package

For the same reason as `../onchain`: Cargo unifies semver-compatible versions
within one lock, so putting Cairo Native in the recorder's lock would re-resolve
the recorder's dependency tree, and building it needs an LLVM/MLIR 19 toolchain the
recorder does not. Here the cairo-lang crates are pinned to the recorder's exact
release (`=2.17.0-rc.4`), which Cairo Native `0.9.0-rc.6` accepts (`~2.17.0-rc.4`;
it is the newest Cairo Native release that does), so both packages compile against
the same `../corelib`.

## How it works

1. **Compile** (`src/compile.rs`): the Cairo file is compiled to Sierra as a debug
   build (optimisations off: no inlining, no constant folding), with the two debug
   maps the compiler can attach to a Sierra program's annotations, the ones Scarb
   writes with `unstable-add-statements-code-locations-debug-info` and
   `unstable-add-functions-debug-info`:
   * statement index → the Cairo spans that produced it;
   * Sierra function → its file and span, and Sierra variable id → Cairo variable
     name.
2. **Run** (`src/backend.rs`) on either backend. Both produce the same thing: for
   every executed statement, its index and the live Sierra variables just before
   it ran (`sierra_emu::ProgramTrace`).
   * *Cairo Native* with its `with-trace-dump` feature: the compiler inserts, before
     every statement, calls that copy the live variables into a process-global
     trace. The program runs JIT-compiled.
   * *sierra-emu*: `VirtualMachine::step` returns each statement's pre-state, so the
     tracer observes it one statement at a time; sierra-emu is used unmodified.
3. **Convert** (`src/ctfs.rs`): the call structure is recovered from the Sierra
   program (a `function_call<F>` is followed by `F`'s entry statement, which the
   converter checks; a `return` ends the frame). Steps are emitted when a user
   frame's Cairo position (line, column) changes; at each step, the live variables
   that hold a named Cairo variable are recorded with their values. Corelib frames
   are tracked but not stepped.

No change to Cairo Native or sierra-emu is needed.

## What the evaluation found

* **Trace-dump output**: one entry per executed Sierra statement, with every live
  variable's value, decoded by Cairo Native's runtime into sierra-emu's `Value`
  (felts, integers, structs, enums, arrays, dictionaries, ...). It carries no source
  locations and no names, only Sierra ids, which is exactly what the compiler's
  debug maps are keyed by. On the programs the tests run, it equals sierra-emu's
  trace statement for statement and value for value.
* **sierra-emu**: needs no instrumentation at all, `step()` already exposes what is
  needed, and no LLVM. Its cost is interpretation speed (see the benchmark).
* **Native debug info**: every MLIR operation, and every row of the DWARF line
  table LLVM derives from them, is located at `program.sierra:<line>`, where `line - (types + libfuncs + 3)`
  is the Sierra statement index. No Cairo file appears. So native code is mappable
  to Cairo source by composing that line with the compiler's statement map, with
  no fork; carrying Cairo locations in the DWARF itself would need a change to
  Cairo Native. (cairo-lang 2.17 prints an `F<n>:` label line before each function,
  which Cairo Native's line formula does not count, so the `program.sierra` written
  by `NATIVE_DEBUG_DUMP=1` drifts from the DWARF lines by one line per preceding
  function. The statement-index decoding is unaffected.)
* **Unmapped statements**: in user functions, the compiler gives no location to
  its frame bookkeeping (`disable_ap_tracking`, `alloc_local`, `finalize_locals`)
  and to the constants a debug build materialises at a function's start
  (`const_as_immediate`). A line whose only code is a literal (`let a = 10;`) is
  therefore never stepped; the variable's value shows from the next step on.
* **Names**: Sierra function names carry the crate and the file module
  (`flow_test::flow_test::main` for a single-file crate).

## Benchmark: tracing cost against the CASM path

`cargo run --release -- bench <file> -o <scratch> --repetitions 5` (`just
native-bench`) runs one program on all three backends, five times, and reports the
median of each phase (see `src/bench.rs` for what each phase covers; the CASM
phase is cairo-lang-runner's `SierraCasmRunner` running in cairo-vm with its
profiler mapping every CASM step to its Sierra statement).

Measured on a 4-vCPU Intel Xeon @ 2.10 GHz VM (Linux 6.18, 15 GB RAM, rustc 1.97,
LLVM 19.1.7), release build, otherwise idle:

| `test-programs/fib_loops.cairo` (183,323 Sierra statements, 148,507 CASM steps) | median ms |
| --- | ---: |
| CASM: compile Sierra→CASM | 1.1 |
| CASM: execute + trace + map to statements | 37 |
| Native: compile Sierra→MLIR | 62 |
| Native: JIT | 888 |
| Native: execute with trace dump | 190 (250 in an earlier run) |
| sierra-emu: execute + trace | 261 |
| CTFS conversion (either backend) | 203 |

Relative to CASM, CTFS conversion left out: Native executes and traces in
5.1-6.5x the CASM time (30x with its compilation), sierra-emu in 7.1x (6.9x
with compilation). On `flow_test.cairo` (29 statements) execution is under a
millisecond everywhere and Native's 128 ms of compilation is the whole cost.

What the figures say:

* With the trace dump on, native code is no faster than CASM: every statement
  calls back into the runtime, which takes a lock and decodes every live variable.
  The dump is a debugging feature, and costs like one.
* Native compilation (mostly LLVM's JIT) dominates any short run; it would only
  amortise over many runs of one compiled program, which a recording does not do.
* sierra-emu traces at about native-with-trace-dump speed with no compilation and
  no LLVM, so for recording it is the cheaper backend; Native matters only when the
  recording must come from the code the sequencer runs.
* The conversion's flat ~200 ms is the trace writer's, not the backends': its
  live-page heartbeat thread sleeps in 200 ms ticks and closing the writer waits
  for it.

## Tests

`cargo test --locked` (needs LLVM/MLIR 19, `../corelib`, and `ct-print` in the
`codetracer-trace-format-nim` sibling; each is a loud failure when absent):

* `test_cairo_native_trace_dump`: records two programs with Cairo Native and reads
  the CTFS back with `ct-print`: call tree, stepped lines and columns, variable
  values, return values.
* `test_sierra_emu_tracing`: the per-statement hook sees exactly sierra-emu's own
  trace; a loop program's recording (calls per iteration, lines per iteration,
  values); Cairo Native's trace and recording are identical to sierra-emu's.
* `test_cairo_native_feasibility`: the compiled module's MLIR locations, and the
  DWARF line table of its object code (read with LLVM's `llvm-dwarfdump`), decode
  to Sierra statements (every statement has a DWARF row), name no Cairo file, and
  compose with the compiler's map to the program's lines; native state uses the
  Sierra variable ids the compiler names; native state equals sierra-emu's.
* `recording_twice_into_one_directory_rewrites_the_container`: re-recording a
  program into a directory that holds its recording finds the rewritten container.

## Toolchain

LLVM 19 with MLIR. On Ubuntu 24.04, from apt.llvm.org:

```
wget -qO- https://apt.llvm.org/llvm-snapshot.gpg.key | tee /etc/apt/trusted.gpg.d/apt.llvm.org.asc
echo "deb http://apt.llvm.org/noble/ llvm-toolchain-noble-19 main" > /etc/apt/sources.list.d/llvm19.list
apt-get update
apt-get install -y llvm-19 llvm-19-dev llvm-19-runtime clang-19 clang-tools-19 lld-19 libpolly-19-dev libmlir-19-dev mlir-19-tools
export MLIR_SYS_190_PREFIX=/usr/lib/llvm-19 LLVM_SYS_191_PREFIX=/usr/lib/llvm-19 TABLEGEN_190_PREFIX=/usr/lib/llvm-19
```
