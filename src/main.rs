//! The `loadmaster` command line: one module per command, and what they share.

mod cancel;
mod check;
mod config;
mod cpu;
mod doctor;
mod error;
mod guide;
mod held;
mod history;
mod json;
mod process;
mod queue;
mod report;
mod run;
mod runner;
mod status;
mod time;
mod tune;
mod usual;
mod words;

use clap::{Parser, Subcommand};

use crate::words::say;

/// loadmaster itself failed, following the `env`/`timeout` convention.
const EXIT_ERROR: i32 = 125;

#[derive(Parser)]
#[command(
    name = "loadmaster",
    version,
    about = "Weighted job admission for parallel AI agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// How AI agents run checks here: the rules, and this repository's tasks
    Guide,
    /// Whether loadmaster works for agents here (their tool's sandbox and
    /// timeouts, the configs, the queue), and what to change where not; exit
    /// code 1 if something does not work
    Doctor(doctor::Args),
    /// Run a task from .loadmaster.toml once its weight fits in the machine's capacity
    Run(run::Args),
    /// Show running and waiting jobs
    Status(status::Args),
    /// Reclaim places and slots held by jobs whose processes are gone
    Clean,
    /// Summarize the history log: results, run and wait times, load
    Report(report::Args),
    /// What other weights or min_weights of this checkout's tasks would have
    /// done to this machine's checks, replayed through the admission rule
    Tune(tune::Args),
    /// Validate .loadmaster.toml and the machine config, and show what they
    /// mean on this machine; does not touch the queue
    Check(check::Args),
    /// Stop jobs, waiting or running, and wait until they have left the queue
    Cancel(cancel::Args),
    /// Exit 0 if this process runs inside a loadmaster job started from this
    /// checkout, 1 if not; for scripts that must only run through the queue
    Held(held::Args),
}

fn main() {
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        let _ = e.print();
        std::process::exit(if e.use_stderr() { EXIT_ERROR } else { 0 });
    });
    let result = match cli.command {
        Cmd::Guide => guide::run(),
        Cmd::Doctor(args) => doctor::run(args),
        Cmd::Run(args) => run::run(args),
        Cmd::Status(args) => status::run(args),
        Cmd::Clean => cancel::clean(),
        Cmd::Report(args) => report::run(args),
        Cmd::Tune(args) => tune::run(args),
        Cmd::Check(args) => check::run(args),
        Cmd::Cancel(args) => cancel::run(args),
        Cmd::Held(args) => held::run(args),
    };
    let code = result.unwrap_or_else(|e| {
        say!("loadmaster: error: {e}");
        if let Some(next) = e.next() {
            say!("loadmaster: next: {next}");
        }
        EXIT_ERROR
    });
    std::process::exit(code);
}
