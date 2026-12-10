use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use codetracer_cairo_native::{bench, record, Backend};

#[derive(Parser)]
#[command(
    name = "codetracer-cairo-native",
    about = "Record Cairo programs run by Cairo Native or sierra-emu as CodeTracer traces"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum BackendArg {
    Native,
    SierraEmu,
}

#[derive(Subcommand)]
enum Command {
    /// Compile a Cairo file, run its `main`, and write a CTFS recording.
    Record {
        /// The Cairo source file.
        source: PathBuf,
        /// Output directory.
        #[arg(short, long)]
        out_dir: PathBuf,
        #[arg(long, value_enum, default_value = "native")]
        backend: BackendArg,
    },
    /// Time CASM, Cairo Native and sierra-emu tracing of one program.
    Bench {
        source: PathBuf,
        /// Scratch directory for the recordings the benchmark writes.
        #[arg(short, long)]
        out_dir: PathBuf,
        #[arg(long, default_value_t = 5)]
        repetitions: usize,
    },
}

fn main() -> eyre::Result<()> {
    match Cli::parse().command {
        Command::Record {
            source,
            out_dir,
            backend,
        } => {
            let backend = match backend {
                BackendArg::Native => Backend::Native,
                BackendArg::SierraEmu => Backend::SierraEmu,
            };
            let conv = record(&source, &out_dir, backend)?;
            eprintln!(
                "wrote {}: {} Sierra statements, {} steps, {} calls",
                conv.ct_file.display(),
                conv.stats.statements,
                conv.stats.steps,
                conv.stats.calls
            );
        }
        Command::Bench {
            source,
            out_dir,
            repetitions,
        } => {
            let report = bench::bench(&source, &out_dir, repetitions)?;
            print!("{}", report.to_text());
        }
    }
    Ok(())
}
