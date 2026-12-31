//! Owl beside graph databases and databases that join. What it found is in
//! `docs/GRAPH_BENCHMARK.md`, and how it came about in
//! `docs/GRAPH_BENCHMARK_PLAN.md`.

mod bolt;
mod compare;
mod dgraph;
mod durability;
mod graph;
mod mixes;
mod mongo;
mod neo4j;
mod reads;
mod sqlite;
mod started;
mod systems;
mod writes;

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
    /// Load each system with the graph, require the nine reads to be
    /// answered alike, and time them for one client.
    Reads {
        #[arg(long, default_value_t = 50_000)]
        people: u32,
        #[arg(long, default_value_t = 500_000)]
        follows: usize,
        /// People asked about in checking each read, of each size.
        #[arg(long, default_value_t = 5)]
        checks: usize,
        /// Times the systems take turns, once each is warm, at each read. None only checks.
        #[arg(long, default_value_t = 3)]
        rounds: usize,
        /// Milliseconds for each form of each read in a round.
        #[arg(long, default_value_t = 400)]
        time: u64,
        /// Only these reads, as in `r8,r9`.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Only these systems, as in `owl,neo4j`.
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,
    },
    /// Load each system with the graph, change it one row and a hundred to a
    /// commit, then mix reads and writes for 1, 8 and 64 clients, and require
    /// each system to hold what it was told.
    Writes {
        #[arg(long, default_value_t = 50_000)]
        people: u32,
        #[arg(long, default_value_t = 500_000)]
        follows: usize,
        /// Times the systems take turns at everything. None only checks.
        #[arg(long, default_value_t = 3)]
        rounds: usize,
        /// Milliseconds measured each time.
        #[arg(long, default_value_t = 3000)]
        time: u64,
        /// Only what has a name holding one of these, as in `follow,31%`.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Only these of `owl`, `postgres`, `sqlite`, `mongodb`, `neo4j` and
        /// `dgraph`.
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,
        /// Run Dgraph with its default setting, which does not flush.
        #[arg(long)]
        dgraph_relaxed: bool,
    },
}

fn main() -> anyhow::Result<()> {
    match Arguments::parse().command {
        Command::Durability { seconds, only } => durability::run(seconds, &only),
        Command::Reads { people, follows, checks, rounds, time, only, systems } => compare::run(&compare::Settings {
            people,
            follows,
            checks,
            rounds,
            time: std::time::Duration::from_millis(time),
            only,
            systems,
        }),
        Command::Writes { people, follows, rounds, time, only, systems, dgraph_relaxed } => mixes::run(&mixes::Settings {
            people,
            follows,
            rounds,
            time: std::time::Duration::from_millis(time),
            only,
            systems,
            dgraph_relaxed,
        }),
    }
}
