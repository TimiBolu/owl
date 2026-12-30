//! Owl beside graph databases and databases that join. The plan is in
//! `docs/GRAPH_BENCHMARK_PLAN.md`; so far this holds its first step.

mod dgraph;
mod durability;

use clap::{Parser, Subcommand};

#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// One client adding one row to a commit, on each system in turn, and
    /// how often the disk was told to flush meanwhile.
    Durability {
        /// Measured seconds for each system, after three of warm-up.
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        /// Only the systems whose name holds one of these.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    match Arguments::parse().command {
        Command::Durability { seconds, only } => durability::run(seconds, &only),
    }
}
