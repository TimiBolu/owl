//! Storefront: a commerce workload for Owl, checked and timed against SQLite.
//!
//! `check` loads the same data into both engines and requires every query
//! to return the same rows. `bench` times loading and each query.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use storefront::data;
use storefront::engines::{first_difference, Owl, Postgres, Sqlite};
use serde_json::{json, Value as Json};
use std::path::Path;
use std::time::{Duration, Instant};

macro_rules! queries {
    ($($name:literal),* $(,)?) => {
        [$((
            $name,
            include_str!(concat!("../queries/", $name, ".oql")),
            include_str!(concat!("../queries/", $name, ".sql")),
        )),*]
    };
}

/// Every query, as (name, OQL, SQL).
const QUERIES: [(&str, &str, &str); 16] = queries![
    "q01_order_detail",
    "q02_recent_paid",
    "q03_large_orders_by_country",
    "q04_top_spenders",
    "q05_latest_orders_per_customer",
    "q06_status_summary",
    "q07_monthly_revenue",
    "q08_revenue_by_country",
    "q09_units_by_product",
    "q10_paid_without_tickets",
    "q11_above_own_average",
    "q12_category_tree",
    "q13_customers_by_country",
    "q14_buying_countries",
    "q15_payments_by_method",
    "q16_best_reviewed",
];

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(about = "A commerce workload for Owl, checked and timed against SQLite")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Load both engines with the same data and require identical answers.
    Check {
        /// Number of orders to generate; the other collections scale with it.
        #[arg(long, default_value_t = 2000)]
        orders: usize,
        /// Check against this PostgreSQL server too, for example
        /// "host=127.0.0.1 user=postgres". The schema `owl_check_storefront`
        /// in its database is dropped and made again.
        #[arg(long)]
        postgres: Option<String>,
    },
    /// Time every query over localhost: a running owl-server against a
    /// running PostgreSQL, one client.
    Wire {
        #[arg(long, default_value_t = 100000)]
        orders: usize,
        #[arg(long, default_value_t = 15)]
        samples: usize,
        /// The PostgreSQL server, as for `check`.
        #[arg(long)]
        postgres: String,
    },
    /// Many clients at once against a running owl-server and a running
    /// PostgreSQL: throughput, latency and memory.
    Load {
        #[arg(long, default_value_t = 100000)]
        orders: usize,
        #[arg(long, value_delimiter = ',', default_value = "1,8,32,64")]
        clients: Vec<usize>,
        /// Measured seconds for each cell, after two of warm-up.
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Seconds of rest before each cell, so that a machine that slows as
        /// it warms does not charge one cell for the heat of the last.
        #[arg(long, default_value_t = 0)]
        pause: u64,
        /// The PostgreSQL server, on this machine.
        #[arg(long)]
        postgres: String,
        /// A MongoDB server to load beside them, on this machine.
        #[arg(long)]
        mongodb: Option<String>,
        /// Run only these mixes, by the names the table gives them.
        #[arg(long, value_delimiter = ',')]
        mixes: Vec<String>,
        /// Time only these servers, by the names the table gives them.
        #[arg(long, value_delimiter = ',')]
        servers: Vec<String>,
    },
    /// Report Owl's memory at each stage of loading, checkpointing,
    /// reopening and querying a dataset. SQLite is not involved.
    Memory {
        #[arg(long, default_value_t = 100000)]
        orders: usize,
    },
    /// Time ad-hoc OQL statements against a loaded dataset.
    Time {
        #[arg(long, default_value_t = 10000)]
        orders: usize,
        /// Keep running each statement for this many seconds afterwards and
        /// report the mean, so a sampling profiler can be pointed at it.
        #[arg(long, default_value_t = 0.0)]
        spin: f64,
        /// Statements to time, each run once and then five times. A name
        /// from the benchmark, such as `q02`, stands for that query.
        queries: Vec<String>,
    },
    /// Time loading and every query on both engines.
    Bench {
        /// Order counts to run, smallest first.
        #[arg(long, value_delimiter = ',', default_value = "10000")]
        orders: Vec<usize>,
        /// Timed runs per query, after one untimed first run.
        #[arg(long, default_value_t = 5)]
        samples: usize,
        /// Only run queries whose name contains this text.
        #[arg(long)]
        only: Option<String>,
        /// Give up on a query's remaining samples once one run exceeds this.
        #[arg(long, default_value_t = 30.0)]
        max_seconds: f64,
        /// Write the full report here as JSON.
        #[arg(long)]
        output: Option<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    match Arguments::parse().command {
        Command::Check { orders, postgres } => check(orders, postgres.as_deref()),
        Command::Wire { orders, samples, postgres } => wire(orders, samples, &postgres),
        Command::Load { orders, clients, seconds, pause, postgres, mongodb, mixes, servers } => {
            load_test(orders, &clients, (seconds, pause), &postgres, mongodb.as_deref(), (&mixes, &servers))
        }
        Command::Memory { orders } => memory(orders),
        Command::Time { orders, spin, queries } => {
            let loaded = load(orders)?;
            println!("loaded as pid {}", std::process::id());
            for query in queries {
                let query = QUERIES
                    .iter()
                    .find(|(name, _, _)| name.starts_with(query.as_str()))
                    .map_or(query.clone(), |(_, oql, _)| (*oql).to_string());
                if spin > 0.0 {
                    let started = Instant::now();
                    let mut runs = 0u32;
                    while started.elapsed().as_secs_f64() < spin {
                        loaded.owl.query(&query)?;
                        runs += 1;
                    }
                    println!(
                        "{:>10.3} ms mean over {runs} runs",
                        started.elapsed().as_secs_f64() * 1000.0 / f64::from(runs)
                    );
                }
                match time(5, 30.0, || Ok(loaded.owl.query(&query)?.len())) {
                    Ok((first, median, rows)) => println!(
                        "{:>10.3} ms first {:>10.3} ms median {:>7} rows  [{}]  {}",
                        first,
                        median.unwrap_or(first),
                        rows,
                        loaded.owl.explain(&query).unwrap_or_default(),
                        query
                    ),
                    Err(error) => println!("failed: {error}  {query}"),
                }
                // What reading the text costs on its own, so it can be set
                // beside the whole run above.
                let started = Instant::now();
                for _ in 0..1000 {
                    std::hint::black_box(owl_db::parse_oql(std::hint::black_box(&query)).is_ok());
                }
                println!(
                    "{:>10.3} ms to parse, mean of 1000",
                    started.elapsed().as_secs_f64()
                );
            }
            Ok(())
        }
        Command::Bench {
            orders,
            samples,
            only,
            max_seconds,
            output,
        } => bench(&orders, samples, only.as_deref(), max_seconds, output.as_deref()),
    }
}

struct Loaded {
    _directory: tempfile::TempDir,
    owl: Owl,
    sqlite: Sqlite,
    rows: usize,
    owl_load: Duration,
    sqlite_load: Duration,
    owl_bytes: u64,
    sqlite_bytes: u64,
}

fn load(orders: usize) -> Result<Loaded> {
    let data = data::generate(orders);
    let directory = storefront::scratch()?;
    let owl_directory = directory.path().join("owl");
    let sqlite_directory = directory.path().join("sqlite");
    std::fs::create_dir_all(&owl_directory)?;
    std::fs::create_dir_all(&sqlite_directory)?;

    let owl = Owl::open(&owl_directory.join("storefront.owl"))?;
    let started = Instant::now();
    owl.load(&data).context("loading Owl")?;
    // STOREFRONT_SKIP_CHECKPOINT leaves Owl's data in its in-memory
    // overlay, to separate the cost of reading checkpointed records.
    if std::env::var_os("STOREFRONT_SKIP_CHECKPOINT").is_none() {
        owl.checkpoint()?;
    }
    let owl_load = started.elapsed();

    let mut sqlite = Sqlite::open(&sqlite_directory.join("storefront.sqlite"))?;
    let started = Instant::now();
    sqlite.load(&data).context("loading SQLite")?;
    sqlite.checkpoint()?;
    let sqlite_load = started.elapsed();

    Ok(Loaded {
        owl_bytes: directory_bytes(&owl_directory)?,
        sqlite_bytes: directory_bytes(&sqlite_directory)?,
        rows: data.rows(),
        _directory: directory,
        owl,
        sqlite,
        owl_load,
        sqlite_load,
    })
}

fn directory_bytes(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total += if metadata.is_dir() {
            directory_bytes(&entry.path())?
        } else {
            metadata.len()
        };
    }
    Ok(total)
}

/// The queries PostgreSQL has to be asked differently.
const POSTGRES_QUERIES: [(&str, &str); 3] = [
    ("q01_order_detail", include_str!("../queries/q01_order_detail.pg.sql")),
    ("q05_latest_orders_per_customer", include_str!("../queries/q05_latest_orders_per_customer.pg.sql")),
    ("q12_category_tree", include_str!("../queries/q12_category_tree.pg.sql")),
];

fn load_test(
    orders: usize,
    clients: &[usize],
    timing: (u64, u64),
    connection: &str,
    mongodb: Option<&str>,
    only: (&[String], &[String]),
) -> Result<()> {
    // SQLite counts its memory under one lock, which many connections queue
    // for. It can only be turned off before the library is first used.
    // SAFETY: nothing has opened a database or started a thread yet.
    let set = unsafe { rusqlite::ffi::sqlite3_config(rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS, 0) };
    anyhow::ensure!(set == rusqlite::ffi::SQLITE_OK, "SQLite was already in use");
    let data = data::generate(orders);
    let directory = storefront::scratch()?;
    let path = directory.path().join("storefront.owl");
    let owl = Owl::open(&path)?;
    owl.load(&data).context("loading Owl")?;
    owl.checkpoint()?;
    // The server opens the database itself.
    drop(owl);
    let postgres =
        Postgres::open(connection, "owl_check_storefront", include_str!("../schema.sql"))?;
    postgres.load(&data).context("loading PostgreSQL")?;
    postgres.execute(storefront::load::LIST_INDEXES)?;
    postgres.execute("VACUUM ANALYZE")?;
    let embedded_path = directory.path().join("storefront.sqlite");
    let mut embedded = Sqlite::open(&embedded_path)?;
    embedded.load(&data).context("loading SQLite")?;
    embedded.connection().execute_batch(storefront::load::LIST_INDEXES)?;
    embedded.connection().execute_batch("ANALYZE")?;
    drop(embedded);
    if let Some(uri) = mongodb {
        storefront::mongo::Mongo::connect(uri, true)?.load(&data).context("loading MongoDB")?;
    }
    println!("{} rows loaded into each engine ({orders} orders)", data.rows());
    storefront::load::measure(&path, &data, &postgres, connection, mongodb, &embedded_path, clients, timing, only)
}

fn wire(orders: usize, samples: usize, connection: &str) -> Result<()> {
    let data = data::generate(orders);
    let directory = storefront::scratch()?;
    let path = directory.path().join("storefront.owl");
    let owl = Owl::open(&path)?;
    owl.load(&data).context("loading Owl")?;
    owl.checkpoint()?;
    // The server opens the database itself.
    drop(owl);
    let postgres =
        Postgres::open(connection, "owl_check_storefront", include_str!("../schema.sql"))?;
    postgres.load(&data).context("loading PostgreSQL")?;
    println!("{} rows loaded into each engine ({orders} orders)", data.rows());
    let cases: Vec<_> = QUERIES
        .iter()
        .map(|(name, oql, sql)| storefront::wire::Case {
            name,
            oql,
            sql: POSTGRES_QUERIES
                .iter()
                .find(|(query, _)| query == name)
                .map_or(sql, |(_, sql)| sql),
        })
        .collect();
    storefront::wire::measure(&path, &postgres, &cases, samples)
}

fn check(orders: usize, postgres: Option<&str>) -> Result<()> {
    let loaded = load(orders)?;
    let postgres = postgres
        .map(|connection| {
            let postgres =
                Postgres::open(connection, "owl_check_storefront", include_str!("../schema.sql"))?;
            postgres.load(&data::generate(orders)).context("loading PostgreSQL")?;
            anyhow::Ok(postgres)
        })
        .transpose()?;
    println!("{} rows loaded into each engine\n", loaded.rows);
    let mut failures = 0;
    for (name, oql, sql) in QUERIES {
        let outcome = loaded
            .owl
            .query(oql)
            .map_err(|error| format!("Owl failed: {error}"))
            .and_then(|owl| {
                let sqlite = loaded
                    .sqlite
                    .query(sql)
                    .map_err(|error| format!("SQLite failed: {error}"))?;
                if let Some(difference) = first_difference(&owl, &sqlite) {
                    return Err(difference);
                }
                if let Some(postgres) = &postgres {
                    let sql = POSTGRES_QUERIES
                        .iter()
                        .find(|(query, _)| *query == name)
                        .map_or(sql, |(_, sql)| *sql);
                    let answer =
                        postgres.query(sql).map_err(|error| format!("PostgreSQL failed: {error:#}"))?;
                    if let Some(difference) = first_difference(&owl, &answer) {
                        return Err(difference.replace("SQLite", "PostgreSQL"));
                    }
                }
                Ok(owl.len())
            });
        match outcome {
            Ok(rows) => println!("  same   {name}  ({rows} row(s))"),
            Err(problem) => {
                failures += 1;
                println!("  DIFFER {name}\n         {problem}");
            }
        }
    }
    if failures > 0 {
        return Err(anyhow!("{failures} of {} queries differ", QUERIES.len()));
    }
    println!("\nAll {} queries return the same rows on both engines.", QUERIES.len());
    Ok(())
}

/// The first run and the median of the timed runs, in milliseconds. `None`
/// for the median when a run was too slow to repeat.
fn time(
    samples: usize,
    max_seconds: f64,
    mut run: impl FnMut() -> Result<usize>,
) -> Result<(f64, Option<f64>, usize)> {
    let started = Instant::now();
    let rows = run()?;
    let first = started.elapsed().as_secs_f64() * 1000.0;
    if first > max_seconds * 1000.0 {
        return Ok((first, None, rows));
    }
    let mut timings = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        run()?;
        timings.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    timings.sort_by(f64::total_cmp);
    Ok((first, timings.get(timings.len() / 2).copied(), rows))
}

fn bench(
    scales: &[usize],
    samples: usize,
    only: Option<&str>,
    max_seconds: f64,
    output: Option<&Path>,
) -> Result<()> {
    let mut report = Vec::new();
    for &orders in scales {
        let loaded = load(orders)?;
        let rate = |duration: Duration| loaded.rows as f64 / duration.as_secs_f64();
        println!("\n== {orders} orders, {} rows in total ==", loaded.rows);
        println!(
            "load     Owl {:>8.2}s ({:>8.0} rows/s, {:>6.1} MiB)   SQLite {:>8.2}s ({:>8.0} rows/s, {:>6.1} MiB)",
            loaded.owl_load.as_secs_f64(),
            rate(loaded.owl_load),
            loaded.owl_bytes as f64 / 1_048_576.0,
            loaded.sqlite_load.as_secs_f64(),
            rate(loaded.sqlite_load),
            loaded.sqlite_bytes as f64 / 1_048_576.0,
        );
        println!(
            "\n{:<32} {:>11} {:>11} {:>8}  {}",
            "query", "Owl ms", "SQLite ms", "ratio", "Owl path"
        );
        let mut results = Vec::new();
        for (name, oql, sql) in QUERIES {
            if only.is_some_and(|text| !name.contains(text)) {
                continue;
            }
            let path = loaded.owl.explain(oql).unwrap_or_else(|error| error.to_string());
            let owl = time(samples, max_seconds, || Ok(loaded.owl.query(oql)?.len()));
            let sqlite = time(samples, max_seconds, || Ok(loaded.sqlite.query(sql)?.len()))?;
            let sqlite_ms = sqlite.1.unwrap_or(sqlite.0);
            match owl {
                Ok((first, median, rows)) => {
                    let owl_ms = median.unwrap_or(first);
                    println!(
                        "{:<32} {:>11.3} {:>11.3} {:>7.1}x  {}{}",
                        name,
                        owl_ms,
                        sqlite_ms,
                        owl_ms / sqlite_ms.max(0.000_001),
                        path,
                        if median.is_none() { "  (single run)" } else { "" }
                    );
                    results.push(json!({
                        "query": name, "rows": rows, "owl_path": path,
                        "owl_first_ms": first, "owl_median_ms": median,
                        "sqlite_first_ms": sqlite.0, "sqlite_median_ms": sqlite.1,
                    }));
                }
                Err(error) => {
                    println!("{name:<32} failed: {error}");
                    results.push(json!({ "query": name, "error": error.to_string() }));
                }
            }
        }
        report.push(json!({
            "orders": orders,
            "rows": loaded.rows,
            "load": {
                "owl_seconds": loaded.owl_load.as_secs_f64(),
                "sqlite_seconds": loaded.sqlite_load.as_secs_f64(),
                "owl_bytes": loaded.owl_bytes,
                "sqlite_bytes": loaded.sqlite_bytes,
            },
            "queries": results,
        }));
    }
    if let Some(path) = output {
        std::fs::write(path, serde_json::to_string_pretty(&Json::Array(report))?)?;
        println!("\nreport written to {}", path.display());
    }
    Ok(())
}

/// This process's memory, in MiB: its physical footprint where the system
/// reports one, which leaves out pages it has freed, and otherwise its
/// resident size, which does not.
fn resident_mib() -> f64 {
    let pid = std::process::id().to_string();
    let run = |program: &str, arguments: &[&str]| {
        std::process::Command::new(program)
            .args(arguments)
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
    };
    // "name [pid]: 64-bit    Footprint: 1233 KB (...)"
    let footprint = run("footprint", &[&pid]).and_then(|text| {
        let line = text.lines().find(|line| line.contains("Footprint:"))?;
        let mut words = line.split("Footprint:").nth(1)?.split_whitespace();
        let amount = words.next()?.parse::<f64>().ok()?;
        Some(match words.next()? {
            "KB" => amount / 1024.0,
            "MB" => amount,
            "GB" => amount * 1024.0,
            _ => return None,
        })
    });
    footprint.unwrap_or_else(|| {
        run("ps", &["-o", "rss=", "-p", &pid])
            .and_then(|text| text.trim().parse::<f64>().ok())
            .map_or(0.0, |kib| kib / 1024.0)
    })
}

fn memory(orders: usize) -> Result<()> {
    let directory = storefront::scratch()?;
    let path = directory.path().join("storefront.owl");
    let stage = |name: &str, owl: Option<&Owl>| -> Result<()> {
        let residency = match owl {
            Some(owl) => {
                let (live, resident, lazy) = owl.residency("orders")?;
                format!("orders: {live} live, {resident} decoded in memory, {lazy} in segments only")
            }
            None => String::new(),
        };
        println!("{name:<34} {:>9.1} MiB   {residency}", resident_mib());
        // STOREFRONT_PAUSE holds the process for that many seconds after
        // the stage STOREFRONT_PAUSE_AT names ("reopened" unless set), so a
        // heap inspector can be pointed at it.
        let pause_at = std::env::var("STOREFRONT_PAUSE_AT").unwrap_or_else(|_| "reopened".into());
        if let Some(seconds) = std::env::var("STOREFRONT_PAUSE")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|_| pause_at == name)
        {
            println!("pausing {seconds}s as pid {}", std::process::id());
            std::thread::sleep(Duration::from_secs(seconds));
        }
        Ok(())
    };
    stage("start", None)?;
    let data = data::generate(orders);
    let rows = data.rows();
    stage("data generated", None)?;
    let owl = Owl::open(&path)?;
    owl.load(&data)?;
    stage("loaded", Some(&owl))?;
    drop(data);
    stage("generated data dropped", Some(&owl))?;
    owl.checkpoint()?;
    stage("checkpointed", Some(&owl))?;
    owl.compact()?;
    stage("compacted", Some(&owl))?;
    for (_, oql, _) in QUERIES {
        owl.query(oql)?;
    }
    stage("all 16 queries run", Some(&owl))?;
    drop(owl);
    stage("closed", None)?;
    let owl = Owl::open(&path)?;
    stage("reopened", Some(&owl))?;
    owl.query("orders.count()")?;
    stage("counted orders", Some(&owl))?;
    for (_, oql, _) in QUERIES {
        owl.query(oql)?;
    }
    stage("all 16 queries run", Some(&owl))?;
    println!(
        "{rows} rows, {:.1} MiB on disk",
        directory_bytes(directory.path())? as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}
