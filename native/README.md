# codetracer-cairo-native

Records Cairo programs as **Cairo Native** runs them (Sierra compiled to machine
code through MLIR/LLVM), or as the **sierra-emu** interpreter runs them, and maps every executed Sierra statement to Cairo source.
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
   program (a `function_call<F>` or `coupon_call<F>` is followed by `F`'s entry
   statement, which the converter checks; a `return` ends the frame). Corelib
   frames are tracked but not stepped. In a user frame:
   * a step is emitted when the Cairo position (line, column) changes. A
     statement's position is its innermost location in the user's file, macro
     expansions included, so a line that only calls `array!` or `assert!` is
     stepped;
   * each step carries the frame's Cairo variables: for each name the debug map
     gives a Sierra variable, the value its newest live copy last held. A value
     stays visible after Sierra consumes its last copy (a `let` is immutable, and a
     `mut` reassignment is a new Sierra variable of the same name). A `while`
     loop is a generated function of the variables it captures, under their own
     names; the debug map names none of the values it hands back to its caller,
     so when a loop's frame returns, its values become the caller's;
   * implicits (gas, range check, ...) and `PanicResult` values (the not yet
     unwrapped result of an operation that can panic) are never shown as a
     variable, though the compiler attributes them to the variable being
     assigned; a function's `PanicResult::Ok` return is shown unwrapped.

No change to Cairo Native or sierra-emu is needed.

## What the evaluation found

* **Trace-dump output**: one entry per executed Sierra statement, with every live
  variable's value, decoded by Cairo Native's runtime into sierra-emu's `Value`.
  It carries no source locations and no names, only Sierra ids, which is exactly
  what the compiler's debug maps are keyed by; its type ids carry no debug names,
  so a type is identified by id against the program. On the programs the tests
  run, it equals sierra-emu's trace statement for statement and value for value,
  and the two recordings are identical.
* **Arrays crash the trace dump**: with Cairo Native `0.9.0-rc.6`, a run in
  which an array is live dies with SIGSEGV while the trace-dump runtime decodes
  the array (the array case of `value_from_ptr` in `src/metadata/trace_dump.rs`,
  which reads the elements through `ArrayAbi::ptr`); the root cause was not
  pinned down here. A later upstream change to the array ABI touches that code.
  Until a release with a fix
  can be used, `record --backend native` refuses a run in which an array is live
  at any statement (it finds out by running the program in sierra-emu first) and
  says to use sierra-emu, which records arrays.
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
median of each phase (see `src/bench.rs` for what each phase covers). The CASM
baseline is not the recorder's own tracer: it is cairo-lang-runner's
`SierraCasmRunner` running the program in cairo-vm with its trace on and its
profiler mapping every CASM step to its Sierra statement, with no variable
decoding. It is the cost of the same run, traced to Sierra statements, on the
CASM path.

Measured on a 4-vCPU Intel Xeon @ 2.10 GHz VM (Linux 6.18, 15 GB RAM, rustc 1.97,
LLVM 19.1.7), release build, nothing else running. Each figure is the range of
the medians of three `bench` runs:

| `test-programs/fib_loops.cairo` (183,323 Sierra statements, 148,507 CASM steps) | median ms |
| --- | ---: |
| CASM: compile Sierra→CASM | 1.2–1.7 |
| CASM: execute + trace + map to statements | 39–54 |
| Native: compile Sierra→MLIR | 65–88 |
| Native: JIT | 968–1095 |
| Native: execute with trace dump | 211–273 |
| sierra-emu: execute + trace | 274–338 |
| CTFS conversion (either backend) | 203–204 |

Relative to CASM (a backend's phase medians summed, over CASM's; CTFS conversion
left out), Native executes and traces in 4.7–7.0x the CASM time (25–36x with its
compilation), sierra-emu in 6.3–7.4x (6.1–7.2x with its compilation, which is
CASM's own). The spread between runs on this VM is as wide as the gap between
the two backends' execution. On `flow_test.cairo` (29 statements) execution is
under a millisecond everywhere, and Native's ~128 ms of compilation is the whole
cost.

The Native figures leave out the sierra-emu pre-pass that `record --backend
native` runs first to refuse runs with a live array (see `run_native` in
`src/backend.rs`): a native recording costs at least a full sierra-emu run on top
of the Native phases above.

What the figures say:

* With the trace dump on, native code is slower than CASM: every statement calls
  back into the runtime, which takes a lock and decodes every live variable. The
  dump is a debugging feature, and costs like one.
* Native compilation (mostly LLVM's JIT) dominates any short run; it would only
  amortise over many runs of one compiled program, which a recording does not do.
* sierra-emu traces at about the speed of native code with the trace dump, with
  no compilation and no LLVM, so for recording it is the cheaper backend. Native
  matters when the recording must come from native code itself.
* The conversion's flat ~200 ms is the trace writer's, not the backends': its
  live-page heartbeat thread sleeps in 200 ms ticks and closing the writer waits
  for it.

## Tests

`cargo test --locked` (needs LLVM/MLIR 19, `../corelib`, and `ct-print` in the
`codetracer-trace-format-nim` sibling; each is a loud failure when absent):

* `test_cairo_native_trace_dump`: records two programs with Cairo Native and reads
  the CTFS back with `ct-print`: call tree, stepped lines and columns, no repeated
  step, variable values and when they appear, return values; sierra-emu records
  the first program identically.
* `test_sierra_emu_tracing`: the per-statement hook sees every statement Cairo
  Native ran, with the same state; a loop program's recording (calls per
  iteration, lines per iteration, values, all integers); Cairo Native's recording
  is identical to sierra-emu's.
* `test_cairo_native_feasibility`: the compiled module's MLIR locations, and the
  DWARF line table of its object code (read with LLVM's `llvm-dwarfdump`), decode
  to Sierra statements (every statement has a DWARF row), name no Cairo file, and
  compose with the compiler's map to the program's lines; within a function,
  native state holds each named variable's value under the ids the compiler
  names; native state equals sierra-emu's.
* `test_arrays_and_macros`: sierra-emu records an array and the lines that only
  call `array!` and `assert!`, with integer variables and unwrapped returns;
  Cairo Native refuses the run instead of crashing.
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
