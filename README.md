## codetracer-cairo-recorder

A recorder for Cairo programs that produces [CodeTracer](https://github.com/metacraft-labs/CodeTracer) traces.

> **Note:** This project is in early development. APIs and trace formats may change.
> We welcome contributions and discussion!

### Overview

`codetracer-cairo-recorder` compiles Cairo source files through the
Sierra/CASM pipeline, executes them on the Cairo VM, and captures
step-level execution traces in the canonical CodeTracer CTFS multi-stream
format. It also supports converting `snforge --save-trace-data` output
and replaying on-chain StarkNet transactions.

### Building

```bash
cargo build
```

Or enter the Nix dev shell first:

```bash
nix develop
cargo build
```

### Usage

#### Record a Cairo program

```bash
codetracer-cairo-recorder record <file.cairo> --out-dir <dir>
```

Compiles the `.cairo` source through Sierra/CASM, executes it, and
writes a CTFS trace bundle to `--out-dir`.

The recorder always writes traces in the canonical CodeTracer CTFS
multi-stream format (a single `.ct` container plus
`trace_metadata.json` / `trace_paths.json` sidecars). There is no
`--format` flag — see "Converting traces" below for human-readable
output.

#### Convert an snforge trace

```bash
codetracer-cairo-recorder trace-starknet <snforge-trace.json> --out-dir <dir>
```

Parses the JSON trace output produced by `snforge --save-trace-data` and
converts it to CodeTracer CTFS.

An `event` entry may carry `abi`, the event's entry from the contract
class ABI (`{"name", "kind": "struct", "members": [{"name", "type",
"kind": "key" | "data"}]}`). The first key is the event's selector. With
an ABI, the event's io_event metadata carries the typed payload. Each
member's type is shown by the last segment of its path
(`core::integer::u128` as `u128`), and the event name is shown as the
ABI gives it, for example:

```text
StarknetEvent:0xbeef Transfer { #[key] from: ContractAddress = 0xaaa, to: ContractAddress = 0xbbb, amount: u128 = 100 }
```

Only one-felt member types are read: felt252, addresses, class hashes,
bool, and integers up to 128 bits. A negative signed integer is shown
as negative. The converter refuses an entry in any of these cases:

- the ABI does not match its keys and data;
- the selector is missing;
- a value is out of its member type's range.

A `contract_call` entry for a library call (`LibraryDispatcher`) has a
`class_hash` in place of `callee`. It is recorded as a call frame named
`<dispatcher_trait>::<selector>`, with `call_kind` set to `LibraryCall`.
Without a `dispatcher_trait`, the frame is named
`<class_hash>::<selector>`, the same shape as a contract call's
`<callee>::<selector>`, so use the `call_kind` arg to tell the two
apart.

The converter refuses a trace rather than record a value it would have
to guess at. If any entry has a value that is not of its field's type,
the command exits non-zero, writes nothing and creates no output
directory. Such values include:

- a payload item, syscall argument or map key that is not a felt252;
- an L1 destination wider than 20 bytes;
- a sender that is not a contract address;
- a storage address at or above 2**251;
- a syscall return that does not parse as its `return_kind`.

The error names the entry, the field and the expected type, for example:

```text
l1_message payload[1]: "-2" is not a felt252
syscall get_block_timestamp: return_value: "soon" is not a u64
storage_read 0xcafe:value: address: "0xslot" is not a storage address (a felt below 2**251)
```

#### Replay a StarkNet transaction (stub)

```bash
codetracer-cairo-recorder replay --tx-hash <tx-hash> --rpc-url <url>
```

Replays a StarkNet on-chain transaction with tracing.

#### Converting traces to JSON / text

The recorder is CTFS-only. To convert a recorded `.ct` bundle to a
human-readable form, use `ct print` from
[`codetracer-trace-format-nim`](https://github.com/metacraft-labs/codetracer-trace-format-nim):

```bash
ct-print --json <recording-dir>/<program>.ct
```

`ct-print` accepts `--json`, `--json-events`, `--summary`, and
`--follow` modes; see its `--help` for details. This conversion path
is the canonical way to produce textual oracles for golden-snapshot
tests, debugging, and interop with non-CodeTracer tools.

### Architecture

The recorder is structured around the following modules in `src/`:

| Module | Purpose |
|---|---|
| `main.rs` | CLI entry point (clap) |
| `recorder.rs` | Top-level recording orchestration |
| `tracer.rs` | Step-level trace capture during Cairo VM execution |
| `source_map.rs` | Mapping between CASM offsets and Cairo source locations |
| `starknet.rs` | Parsing and converting snforge / StarkNet trace data |
| `lib.rs` | Public library API |

### Examples

See [`examples/`](examples/README.md) for a walkthrough that records
and replays a few small Cairo and Starknet programs through the `ct`
launcher (`ct record`, `ct replay`, `ct run`), including a
column-aware step-over demo.

### Testing

```bash
cargo test
```

Test programs live in:

- `test-programs/cairo/` -- standalone Cairo programs
- `test-programs/starknet/` -- StarkNet contract examples

### Environment variables

The recorder respects the standard CodeTracer recorder env-var contract
defined in `Recorder-CLI-Conventions.md` §5:

| Variable | CLI equivalent | Description |
|---|---|---|
| `CODETRACER_CAIRO_RECORDER_OUT_DIR` | `--out-dir` | Fallback output directory when `--out-dir` is omitted. The CLI flag always wins. |
| `CODETRACER_CAIRO_RECORDER_DISABLED` | — | Set to `1` or `true` to run the recorder in pass-through mode (no trace artefacts written). |
| `CODETRACER_CAIRO_RECORDER_LOG_LEVEL` | — | Recorder log verbosity (advisory; the Cairo recorder currently logs to stderr unconditionally). |
| `CAIRO_CORELIB_DIR` | — | Path to the Cairo corelib directory. Required unless `nix develop` provides it or the corelib is found relative to the binary / `CARGO_MANIFEST_DIR`. |

### Contributing

We'd be very happy if the community finds this useful, and if anyone wants to:

* Use and test the Cairo support or CodeTracer.
* Provide feedback and discuss alternative implementation ideas: in the issue tracker, or in our [discord](https://discord.gg/qSDCAFMP).
* Contribute code to enhance the Cairo support of CodeTracer.
* Provide [sponsorship](https://opencollective.com/codetracer), so we can hire dedicated full-time maintainers for this project.

### Legal info

LICENSE: MIT

Copyright (c) 2025 Metacraft Labs Ltd
