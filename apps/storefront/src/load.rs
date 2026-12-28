//! Many clients at once: throughput, latency and memory for `owl-server`,
//! PostgreSQL and MongoDB under the requests a storefront makes.
//!
//! Each client is a thread with its own connection that asks again as soon as
//! it is answered. The clients run on the same machine as the servers.

use crate::data::Dataset;
use crate::engines::{first_difference, Postgres};
use crate::mongo::Mongo;
use crate::wire::{serve, with_zulu, Binary};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value as Json};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const ORDER: &str = "orders.where { .id == $p1 }.select { id, status, total, \
    customer: .customer.name, country: .customer.country, \
    items: .items.select { product: .product.name, qty, price } }";
const HISTORY: &str = "orders.where { .customer == $p1 }.sort { .placed.desc, .id.asc }\
    .limit(10).select { id, placed, status, total }";
const RECENT: &str = "orders.where { .status == \"paid\" }.sort { .placed.desc, .id.asc }\
    .limit(20).select { id, placed, total }";
const PAY: &str = "orders.where { .id == $p1 }.update { status: $p2 }";

const HISTORY_SQL: &str = "SELECT id, placed, status, total FROM orders WHERE customer = $1 \
    ORDER BY placed DESC, id ASC LIMIT 10";
const RECENT_SQL: &str = "SELECT id, placed, total FROM orders WHERE status = 'paid' \
    ORDER BY placed DESC, id ASC LIMIT 20";
const PAY_SQL: &str = "UPDATE orders SET status = $2 WHERE id = $1";

/// The statements, in the order every client prepares them.
const OQL: [&str; 4] = [ORDER, HISTORY, RECENT, PAY];
const WRITE: usize = 3;

fn order_sql() -> String {
    include_str!("../queries/q01_order_detail.pg.sql").replace("'o00000042'", "$1")
}

/// What the requests choose from.
struct Keys {
    orders: Vec<String>,
    customers: Vec<String>,
    statuses: Vec<String>,
    /// The status each order has now, as a place in `statuses`, in Owl's
    /// database, in PostgreSQL's and in MongoDB's, so that every write changes
    /// its row.
    owl: Vec<AtomicUsize>,
    postgres: Vec<AtomicUsize>,
    mongo: Vec<AtomicUsize>,
}

/// One request: which statement, and its parameters.
struct Request<'a> {
    statement: usize,
    params: Vec<&'a str>,
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn of<'a>(&mut self, items: &'a [String]) -> &'a str {
        &items[self.below(items.len())]
    }
}

/// The next request. Of the reads, six in ten are one order, three a
/// customer's last ten and one the recent paid list; `writes` in a hundred
/// requests change one order's status instead. `current` is what the database
/// asked holds, and a write takes another status than that.
fn request<'a>(random: &mut Random, keys: &'a Keys, current: &[AtomicUsize], writes: usize) -> Request<'a> {
    if random.below(100) < writes {
        let order = random.below(keys.orders.len());
        let count = keys.statuses.len();
        let step = 1 + random.below(count - 1);
        let change = |status| Some((status + step) % count);
        let was = match current[order].fetch_update(Ordering::Relaxed, Ordering::Relaxed, change) {
            Ok(was) | Err(was) => was,
        };
        let params = vec![keys.orders[order].as_str(), keys.statuses[(was + step) % count].as_str()];
        return Request { statement: WRITE, params };
    }
    match random.below(10) {
        0..=5 => Request { statement: 0, params: vec![random.of(&keys.orders)] },
        6..=8 => Request { statement: 1, params: vec![random.of(&keys.customers)] },
        _ => Request { statement: 2, params: Vec::new() },
    }
}

#[derive(Clone, Copy)]
enum Target {
    Http,
    Binary,
    Postgres,
    /// With whether a write waits for the journal.
    Mongo(bool),
}

enum Connection {
    Http(tokio::runtime::Runtime, owl_client::Client),
    Binary(Binary, Vec<u32>),
    Postgres(postgres::Client, Vec<postgres::Statement>),
    Mongo(Box<Mongo>),
}

struct Servers<'a> {
    http: &'a str,
    binary: std::net::SocketAddr,
    postgres: &'a str,
    mongo: Option<&'a str>,
}

fn connect(target: Target, servers: &Servers) -> Result<Connection> {
    Ok(match target {
        Target::Http => Connection::Http(
            tokio::runtime::Builder::new_current_thread().enable_all().build()?,
            owl_client::Client::builder(servers.http).build(),
        ),
        Target::Binary => {
            let stream = TcpStream::connect(servers.binary)?;
            stream.set_nodelay(true)?;
            let mut binary = Binary(stream);
            let statements = OQL.iter().map(|oql| binary.prepare(oql)).collect::<Result<_>>()?;
            Connection::Binary(binary, statements)
        }
        Target::Postgres => {
            let mut client = postgres::Client::connect(servers.postgres, postgres::NoTls)?;
            client.batch_execute("SET search_path TO owl_check_storefront")?;
            let order = order_sql();
            let statements = [order.as_str(), HISTORY_SQL, RECENT_SQL, PAY_SQL]
                .iter()
                .map(|sql| client.prepare(sql.trim_end().trim_end_matches(';')))
                .collect::<Result<_, _>>()?;
            Connection::Postgres(client, statements)
        }
        Target::Mongo(journal) => {
            let uri = servers.mongo.context("no MongoDB server was named")?;
            Connection::Mongo(Box::new(Mongo::connect(uri, journal)?))
        }
    })
}

impl Connection {
    /// Ask and wait for the answer. An Owl driver decodes it over HTTP; the
    /// others leave the rows as they arrived.
    fn run(&mut self, request: &Request) -> Result<()> {
        match self {
            Connection::Http(runtime, client) => {
                let params: serde_json::Map<String, Json> = request
                    .params
                    .iter()
                    .enumerate()
                    .map(|(at, value)| (format!("p{}", at + 1), json!(value)))
                    .collect();
                runtime.block_on(client.query::<Json>(OQL[request.statement], params))?;
            }
            Connection::Binary(binary, statements) => {
                let op = if request.statement == WRITE { 0x05 } else { 0x03 };
                binary.send(op, statements[request.statement], &request.params)?;
            }
            Connection::Postgres(client, statements) => {
                let params: Vec<&(dyn postgres::types::ToSql + Sync)> = request
                    .params
                    .iter()
                    .map(|value| value as &(dyn postgres::types::ToSql + Sync))
                    .collect();
                if request.statement == WRITE {
                    let changed = client.execute(&statements[WRITE], &params)?;
                    anyhow::ensure!(changed == 1, "updated {changed} rows");
                } else {
                    client.query(&statements[request.statement], &params)?;
                }
            }
            Connection::Mongo(mongo) => {
                mongo.run(request.statement, request.statement == WRITE, &request.params)?;
            }
        }
        Ok(())
    }
}

/// The memory a process holds, shared pages counted by their share, in MiB.
fn held(process: u32) -> f64 {
    std::fs::read_to_string(format!("/proc/{process}/smaps_rollup"))
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|line| line.starts_with("Pss:"))?;
            line.split_whitespace().nth(1)?.parse::<f64>().ok()
        })
        .map_or(0.0, |kib| kib / 1024.0)
}

/// A process and every process it started.
fn family(root: u32) -> Vec<u32> {
    let parents: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let process: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{process}/stat")).ok()?;
            let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
            Some((process, parent))
        })
        .collect();
    let mut family = vec![root];
    let mut at = 0;
    while at < family.len() {
        let parent = family[at];
        family.extend(parents.iter().filter(|(_, of)| *of == parent).map(|(process, _)| *process));
        at += 1;
    }
    family
}

struct Measured {
    per_second: f64,
    p50: f64,
    p99: f64,
    mebibytes: f64,
    errors: usize,
    first_error: Option<String>,
}

/// `clients` asking for `warm` and then for `time`, which is measured.
#[allow(clippy::too_many_arguments)]
fn drive(
    target: Target,
    servers: &Servers,
    keys: &Keys,
    clients: usize,
    writes: usize,
    warm: Duration,
    time: Duration,
    server: &[u32],
    postmaster: u32,
    mongod: u32,
) -> Result<Measured> {
    let (measuring, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let ready = Barrier::new(clients + 1);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..clients)
            .map(|number| {
                let (measuring, stop, ready) = (&measuring, &stop, &ready);
                scope.spawn(move || {
                    let connection = connect(target, servers);
                    ready.wait();
                    let mut connection = connection?;
                    // The same requests in the same order for each target.
                    let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ (number as u64 + 1));
                    let (mut latencies, mut errors, mut first) = (Vec::new(), 0, None);
                    while !stop.load(Ordering::Relaxed) {
                        let current = match target {
                            Target::Postgres => &keys.postgres,
                            Target::Mongo(_) => &keys.mongo,
                            _ => &keys.owl,
                        };
                        let request = request(&mut random, keys, current, writes);
                        let counted = measuring.load(Ordering::Relaxed);
                        let started = Instant::now();
                        let outcome = connection.run(&request);
                        let taken = started.elapsed().as_secs_f64() * 1000.0;
                        match outcome {
                            Ok(()) if counted => latencies.push(taken),
                            Ok(()) => {}
                            Err(error) => {
                                errors += 1;
                                first.get_or_insert_with(|| format!("{error:#}"));
                            }
                        }
                    }
                    Ok::<_, anyhow::Error>((latencies, errors, first))
                })
            })
            .collect();
        ready.wait();
        std::thread::sleep(warm);
        measuring.store(true, Ordering::Relaxed);
        let started = Instant::now();
        std::thread::sleep(time);
        // While every client is still connected.
        let processes = match target {
            Target::Postgres => family(postmaster),
            Target::Mongo(_) => family(mongod),
            _ => server.to_vec(),
        };
        let mebibytes = processes.into_iter().map(held).sum();
        stop.store(true, Ordering::Relaxed);
        let elapsed = started.elapsed().as_secs_f64();
        let (mut latencies, mut errors, mut first_error) = (Vec::new(), 0, None);
        for thread in threads {
            let (mine, failed, first) = thread.join().map_err(|_| anyhow!("a client panicked"))??;
            latencies.extend(mine);
            errors += failed;
            first_error = first_error.or(first);
        }
        latencies.sort_by(f64::total_cmp);
        let at = |share: f64| {
            latencies
                .get(((latencies.len() as f64 * share) as usize).min(latencies.len().saturating_sub(1)))
                .copied()
                .unwrap_or(f64::NAN)
        };
        Ok(Measured {
            per_second: latencies.len() as f64 / elapsed,
            p50: at(0.5),
            p99: at(0.99),
            mebibytes,
            errors,
            first_error,
        })
    })
}

/// Require the three reads to answer alike for a few keys before any of them
/// is timed.
fn same_answers(servers: &Servers, postgres: &Postgres, keys: &Keys) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let owl = owl_client::Client::builder(servers.http).build();
    let mongo = servers.mongo.map(|uri| Mongo::connect(uri, true)).transpose()?;
    for at in 0..20 {
        let order = &keys.orders[at * 997 % keys.orders.len()];
        let customer = &keys.customers[at * 97 % keys.customers.len()];
        for (statement, oql, sql, params, values) in [
            (0, ORDER, order_sql().replace("$1", &format!("'{order}'")), json!({ "p1": order }), vec![order]),
            (1, HISTORY, HISTORY_SQL.replace("$1", &format!("'{customer}'")), json!({ "p1": customer }), vec![customer]),
            (2, RECENT, RECENT_SQL.to_string(), json!({}), vec![]),
        ] {
            let mut answer: Vec<Json> = runtime.block_on(owl.query(oql, params))?;
            answer.iter_mut().for_each(with_zulu);
            let expected = postgres.query(sql.trim_end().trim_end_matches(';'))?;
            if let Some(difference) = first_difference(&answer, &expected) {
                return Err(anyhow!("{oql}: {}", difference.replace("SQLite", "PostgreSQL")));
            }
            if let Some(mongo) = &mongo {
                let values: Vec<&str> = values.iter().map(|value| value.as_str()).collect();
                let theirs = mongo.answer(statement, &values)?;
                if let Some(difference) = first_difference(&answer, &theirs) {
                    return Err(anyhow!("{oql}: {}", difference.replace("SQLite", "MongoDB")));
                }
            }
        }
    }
    Ok(())
}

/// Serve the database at `data` and load it, `postgres` and the MongoDB server
/// if one is named, which hold the same rows, with each number of clients in
/// turn.
pub fn measure(
    data: &Path,
    dataset: &Dataset,
    postgres: &Postgres,
    connection: &str,
    mongodb: Option<&str>,
    clients: &[usize],
    seconds: u64,
) -> Result<()> {
    let server = serve(data)?;
    let servers = Servers { http: &server.http, binary: server.binary, postgres: connection, mongo: mongodb };
    let mut statuses: Vec<String> = dataset.orders.iter().map(|order| order.status.to_string()).collect();
    statuses.sort();
    statuses.dedup();
    let loaded = || {
        dataset
            .orders
            .iter()
            .map(|order| {
                let place = statuses.iter().position(|status| status == order.status);
                AtomicUsize::new(place.unwrap_or_default())
            })
            .collect()
    };
    let keys = Keys {
        owl: loaded(),
        postgres: loaded(),
        mongo: loaded(),
        orders: dataset.orders.iter().map(|order| order.id.to_string()).collect(),
        customers: dataset.customers.iter().map(|customer| customer.id.to_string()).collect(),
        statuses,
    };
    same_answers(&servers, postgres, &keys)?;
    let directory: String = postgres.setting("data_directory")?;
    let postmaster: u32 = std::fs::read_to_string(Path::new(&directory).join("postmaster.pid"))
        .context("the PostgreSQL server must run on this machine, as this user")?
        .lines()
        .next()
        .and_then(|line| line.trim().parse().ok())
        .context("reading postmaster.pid")?;
    println!("PostgreSQL: {}", postgres.settings()?);
    let mut mongod = 0;
    let mut targets = vec![("Owl HTTP", Target::Http), ("Owl bin", Target::Binary), ("PostgreSQL", Target::Postgres)];
    if let Some(uri) = mongodb {
        let (process, settings) = Mongo::connect(uri, true)?.server()?;
        println!("MongoDB: {settings}");
        mongod = process;
        targets.push(("MongoDB", Target::Mongo(true)));
        targets.push(("Mongo j:0", Target::Mongo(false)));
    }
    println!();
    println!(
        "{:<10} {:>7} {:<10} {:>10} {:>9} {:>9} {:>8} {:>6}",
        "mix", "clients", "server", "req/s", "p50 ms", "p99 ms", "MiB", "errors"
    );
    // Every read before any write, so that the reads see the rows as loaded.
    for (mix, writes) in [("reads", 0), ("10% write", 10)] {
        for &count in clients {
            for &(name, target) in &targets {
                let measured = drive(
                    target,
                    &servers,
                    &keys,
                    count,
                    writes,
                    Duration::from_secs(2),
                    Duration::from_secs(seconds),
                    &[server.process.id()],
                    postmaster,
                    mongod,
                )?;
                println!(
                    "{mix:<10} {count:>7} {name:<10} {:>10.0} {:>9.3} {:>9.3} {:>8.0} {:>6}",
                    measured.per_second, measured.p50, measured.p99, measured.mebibytes, measured.errors
                );
                if let Some(error) = measured.first_error {
                    println!("    first error: {error}");
                }
            }
        }
    }
    Ok(())
}
