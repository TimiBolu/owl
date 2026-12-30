//! Many clients at once: throughput, latency and cost for `owl-server`,
//! SQLite, PostgreSQL and MongoDB under the requests a storefront makes.
//!
//! Each client is a thread with its own connection that asks again as soon as
//! it is answered. The clients run on the same machine as the servers.

use crate::data::Dataset;
use crate::engines::{first_difference, Postgres, Sqlite};
use crate::mongo::Mongo;
use crate::wire::{serve, with_zulu, Binary};
use anyhow::{anyhow, bail, Context, Result};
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

/// Place an order of two lines. What is not text is written into the
/// statement, the same for every engine.
const ADD: &str = "orders.insert { id: $p1, customer: $p2, status: $p3, placed: $p4, total: 30.5, \
    items: [ { product: $p5, qty: 1, price: 10.0 }, { product: $p6, qty: 2, price: 10.25 } ] }";
const REMOVE: &str = "orders.where { .id == $p1 }.delete()";

/// One statement, so that PostgreSQL places an order in one round trip.
const ADD_SQL: &str = "WITH placed AS (\
    INSERT INTO orders (id, customer, status, placed, total) VALUES ($1, $2, $3, $4, 30.5) RETURNING id) \
    INSERT INTO order_items (order_id, line, product, qty, price) \
    SELECT placed.id, line, product, qty, price \
    FROM placed, (VALUES (0, $5, 1, 10.0), (1, $6, 2, 10.25)) AS item(line, product, qty, price)";
const REMOVE_SQL: &str = "WITH lines AS (DELETE FROM order_items WHERE order_id = $1) \
    DELETE FROM orders WHERE id = $1";

/// SQLite has no such statement, and no round trip to save: each is a
/// transaction of two.
const SQLITE_ADD: [&str; 2] = [
    "INSERT INTO orders (id, customer, status, placed, total) VALUES (?1, ?2, ?3, ?4, 30.5)",
    "INSERT INTO order_items (order_id, line, product, qty, price) \
        VALUES (?1, 0, ?5, 1, 10.0), (?1, 1, ?6, 2, 10.25)",
];
const SQLITE_REMOVE: [&str; 2] =
    ["DELETE FROM order_items WHERE order_id = ?1", "DELETE FROM orders WHERE id = ?1"];

/// The statements, in the order every client prepares them. From `WRITE` on
/// they change the database.
const OQL: [&str; 6] = [ORDER, HISTORY, RECENT, PAY, ADD, REMOVE];
const WRITE: usize = 3;
const ADD_ORDER: usize = 4;
const REMOVE_ORDER: usize = 5;

/// The ids of the orders the test places, each used once.
static PLACED: AtomicUsize = AtomicUsize::new(0);

fn new_order() -> String {
    format!("n{:09}", PLACED.fetch_add(1, Ordering::Relaxed))
}

#[derive(Clone, Copy)]
enum Mix {
    /// So many requests in a hundred change an order's status; the rest read.
    Reads(usize),
    /// Every request places an order or removes one the client placed.
    AddRemove,
}

/// Indexes that hold all the two lists show, in the order they show it, so that
/// the SQL engines answer them as MongoDB does, from the index alone.
pub const LIST_INDEXES: &str = "
    CREATE INDEX orders_history ON orders(customer, placed DESC, id, status, total);
    CREATE INDEX orders_recent ON orders(status, placed DESC, id, total);";

fn sqlite_order_sql() -> String {
    include_str!("../queries/q01_order_detail.sql").replace("'o00000042'", "$1")
}

/// A connection as an application under load would set it up: every commit on
/// disk before it returns, the file mapped and a writer waited for.
fn sqlite(path: &Path) -> Result<rusqlite::Connection> {
    let connection = rusqlite::Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(10))?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "mmap_size", 1i64 << 30)?;
    connection.pragma_update(None, "cache_size", -65536)?;
    Ok(connection)
}

fn order_sql() -> String {
    include_str!("../queries/q01_order_detail.pg.sql").replace("'o00000042'", "$1")
}

/// What the requests choose from.
struct Keys {
    orders: Vec<String>,
    customers: Vec<String>,
    statuses: Vec<String>,
    /// Each customer's name and country, and the products and their names, for
    /// the copy of them a MongoDB order holds; and times to place orders at.
    buyers: Vec<(String, String)>,
    products: Vec<String>,
    names: Vec<String>,
    times: Vec<String>,
    /// The status each order has now, as a place in `statuses`, in Owl's
    /// database, in PostgreSQL's and in MongoDB's, so that every write changes
    /// its row.
    owl: Vec<AtomicUsize>,
    postgres: Vec<AtomicUsize>,
    sqlite: Vec<AtomicUsize>,
    mongo: Vec<AtomicUsize>,
}

/// One request: which statement, and its parameters.
struct Request<'a> {
    statement: usize,
    params: Vec<&'a str>,
    /// What MongoDB copies into an order it places.
    copies: Vec<&'a str>,
}

impl<'a> Request<'a> {
    fn new(statement: usize, params: Vec<&'a str>) -> Self {
        Self { statement, params, copies: Vec::new() }
    }
}

fn place<'a>(random: &mut Random, keys: &'a Keys, id: &'a str) -> Request<'a> {
    let customer = random.below(keys.customers.len());
    let (first, second) = (random.below(keys.products.len()), random.below(keys.products.len()));
    let params = vec![
        id,
        &keys.customers[customer],
        random.of(&keys.statuses),
        random.of(&keys.times),
        &keys.products[first],
        &keys.products[second],
    ];
    let (name, country) = &keys.buyers[customer];
    let copies = vec![name.as_str(), country, &keys.names[first], &keys.names[second]];
    Request { statement: ADD_ORDER, params, copies }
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
        return Request::new(WRITE, params);
    }
    match random.below(10) {
        0..=5 => Request::new(0, vec![random.of(&keys.orders)]),
        6..=8 => Request::new(1, vec![random.of(&keys.customers)]),
        _ => Request::new(2, Vec::new()),
    }
}

#[derive(Clone, Copy)]
enum Target {
    Http,
    Binary,
    Postgres,
    Sqlite,
    /// With whether a write waits for the journal.
    Mongo(bool),
}

enum Connection {
    Http(tokio::runtime::Runtime, owl_client::Client),
    Binary(Binary, Vec<u32>),
    Postgres(postgres::Client, Vec<postgres::Statement>),
    Mongo(Box<Mongo>),
    Sqlite(rusqlite::Connection, Vec<String>),
}

struct Servers<'a> {
    http: &'a str,
    binary: std::net::SocketAddr,
    postgres: &'a str,
    mongo: Option<&'a str>,
    sqlite: &'a Path,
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
            let statements = [order.as_str(), HISTORY_SQL, RECENT_SQL, PAY_SQL, ADD_SQL, REMOVE_SQL]
                .iter()
                .map(|sql| client.prepare(sql.trim_end().trim_end_matches(';')))
                .collect::<Result<_, _>>()?;
            Connection::Postgres(client, statements)
        }
        Target::Sqlite => {
            let order = sqlite_order_sql();
            let statements = [order.as_str(), HISTORY_SQL, RECENT_SQL, PAY_SQL]
                .iter()
                .map(|sql| sql.trim_end().trim_end_matches(';').replace('$', "?"))
                .chain(SQLITE_ADD.into_iter().chain(SQLITE_REMOVE).map(str::to_string))
                .collect();
            Connection::Sqlite(sqlite(servers.sqlite)?, statements)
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
                let op = if request.statement >= WRITE { 0x05 } else { 0x03 };
                binary.send(op, statements[request.statement], &request.params)?;
            }
            Connection::Postgres(client, statements) => {
                let params: Vec<&(dyn postgres::types::ToSql + Sync)> = request
                    .params
                    .iter()
                    .map(|value| value as &(dyn postgres::types::ToSql + Sync))
                    .collect();
                if request.statement >= WRITE {
                    let changed = client.execute(&statements[request.statement], &params)?;
                    // An order is placed by the two rows of its lines.
                    let expected = if request.statement == ADD_ORDER { 2 } else { 1 };
                    anyhow::ensure!(changed == expected, "changed {changed} rows");
                } else {
                    client.query(&statements[request.statement], &params)?;
                }
            }
            Connection::Sqlite(connection, statements) if request.statement > WRITE => {
                // The pair of statements after the four of the other mixes.
                let pair = 4 + 2 * (request.statement - ADD_ORDER);
                let _writer = SQLITE_WRITER.lock().map_err(|_| anyhow!("a writer panicked"))?;
                connection.prepare_cached("BEGIN IMMEDIATE")?.execute([])?;
                for sql in &statements[pair..pair + 2] {
                    let mut statement = connection.prepare_cached(sql)?;
                    let params = &request.params[..statement.parameter_count()];
                    let changed = statement.execute(rusqlite::params_from_iter(params))?;
                    anyhow::ensure!(changed > 0, "changed no rows");
                }
                connection.prepare_cached("COMMIT")?.execute([])?;
            }
            Connection::Sqlite(connection, statements) => {
                let mut statement = connection.prepare_cached(&statements[request.statement])?;
                let params = rusqlite::params_from_iter(&request.params);
                if request.statement == WRITE {
                    let _writer = SQLITE_WRITER.lock().map_err(|_| anyhow!("a writer panicked"))?;
                    let changed = statement.execute(params)?;
                    anyhow::ensure!(changed == 1, "updated {changed} rows");
                } else {
                    let mut rows = statement.query(params)?;
                    while rows.next()?.is_some() {}
                }
            }
            Connection::Mongo(mongo) => {
                match request.statement {
                    ADD_ORDER => mongo.place(&request.params, &request.copies)?,
                    REMOVE_ORDER => mongo.remove(request.params[0])?,
                    statement => mongo.run(statement, statement == WRITE, &request.params)?,
                }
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

/// The machine's processor time so far in µs, and its disks' bytes written and
/// flushes.
pub fn machine() -> (f64, f64, f64) {
    let ticks: f64 = std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|text| {
            let fields: Vec<f64> = text.lines().next()?.split_whitespace().skip(1).filter_map(|field| field.parse().ok()).collect();
            // All but idle and waiting for disk; guest time is in user time.
            Some(fields.iter().take(8).enumerate().filter(|(at, _)| *at != 3 && *at != 4).map(|(_, ticks)| ticks).sum())
        })
        .unwrap_or(0.0);
    let (mut bytes, mut flushes) = (0.0, 0.0);
    for line in std::fs::read_to_string("/proc/diskstats").unwrap_or_default().lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 18 && std::path::Path::new("/sys/block").join(fields[2]).join("device").exists() {
            bytes += fields[9].parse::<f64>().unwrap_or(0.0) * 512.0;
            flushes += fields[18].parse::<f64>().unwrap_or(0.0);
        }
    }
    // A tick is a hundredth of a second.
    (ticks * 10_000.0, bytes, flushes)
}

/// SQLite takes one writer at a time. Applications queue for it themselves, as
/// here: left to the busy handler, a writer sleeps and tries again.
static SQLITE_WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A figure for each write, where there were writes.
fn per_write(figure: f64) -> String {
    if figure.is_finite() {
        format!("{figure:.2}")
    } else {
        "-".to_string()
    }
}

/// A time, where one was taken.
fn milliseconds(figure: f64) -> String {
    if figure.is_finite() {
        format!("{figure:.3}")
    } else {
        "-".to_string()
    }
}

/// How often the processor has slowed itself for heat, where Linux counts it.
fn slowed() -> u64 {
    std::fs::read_to_string("/sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count")
        .ok()
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or(0)
}

struct Measured {
    per_second: f64,
    p50: f64,
    p99: f64,
    mebibytes: f64,
    /// Processor time the whole machine spent for each request, µs: the
    /// clients' with the server's.
    cpu: f64,
    /// Bytes the disk was sent and times it was told to flush, for each write.
    kib_a_write: f64,
    flushes_a_write: f64,
    errors: usize,
    first_error: Option<String>,
    /// The median time to place an order and to remove one, ms.
    add_p50: f64,
    remove_p50: f64,
}

/// `clients` asking for `warm` and then for `time`, which is measured.
#[allow(clippy::too_many_arguments)]
fn drive(
    target: Target,
    servers: &Servers,
    keys: &Keys,
    clients: usize,
    mix: Mix,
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
                    let (mut latencies, mut errors, mut first, mut wrote) = (Vec::new(), 0, None, 0usize);
                    let (mut adds, mut removes) = (Vec::new(), Vec::new());
                    // The orders this client has placed and not yet removed.
                    let mut mine: Vec<String> = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let current = match target {
                            Target::Postgres => &keys.postgres,
                            Target::Sqlite => &keys.sqlite,
                            Target::Mongo(_) => &keys.mongo,
                            _ => &keys.owl,
                        };
                        let (removing, id) = match mix {
                            Mix::AddRemove => match mine.pop() {
                                Some(id) if random.below(2) == 0 => (true, id),
                                held => {
                                    mine.extend(held);
                                    (false, new_order())
                                }
                            },
                            Mix::Reads(_) => (false, String::new()),
                        };
                        let request = match mix {
                            Mix::Reads(writes) => request(&mut random, keys, current, writes),
                            Mix::AddRemove if removing => Request::new(REMOVE_ORDER, vec![&id]),
                            Mix::AddRemove => place(&mut random, keys, &id),
                        };
                        let counted = measuring.load(Ordering::Relaxed);
                        let started = Instant::now();
                        let outcome = connection.run(&request);
                        let taken = started.elapsed().as_secs_f64() * 1000.0;
                        let statement = request.statement;
                        drop(request);
                        if statement == ADD_ORDER && outcome.is_ok() {
                            mine.push(id);
                        }
                        match outcome {
                            Ok(()) if counted => {
                                latencies.push(taken);
                                wrote += usize::from(statement >= WRITE);
                                match statement {
                                    ADD_ORDER => adds.push(taken),
                                    REMOVE_ORDER => removes.push(taken),
                                    _ => {}
                                }
                            }
                            Ok(()) => {}
                            Err(error) => {
                                errors += 1;
                                first.get_or_insert_with(|| format!("{error:#}"));
                            }
                        }
                    }
                    Ok::<_, anyhow::Error>((latencies, errors, first, wrote, adds, removes))
                })
            })
            .collect();
        ready.wait();
        std::thread::sleep(warm);
        measuring.store(true, Ordering::Relaxed);
        let before = machine();
        let started = Instant::now();
        std::thread::sleep(time);
        // While every client is still connected.
        let processes = match target {
            Target::Postgres => family(postmaster),
            Target::Mongo(_) => family(mongod),
            Target::Sqlite => vec![std::process::id()],
            _ => server.to_vec(),
        };
        let mebibytes = processes.into_iter().map(held).sum();
        let after = machine();
        stop.store(true, Ordering::Relaxed);
        let mut writes_made = 0;
        let elapsed = started.elapsed().as_secs_f64();
        let (mut latencies, mut errors, mut first_error) = (Vec::new(), 0, None);
        let (mut adds, mut removes) = (Vec::new(), Vec::new());
        for thread in threads {
            let (mine, failed, first, wrote, added, removed) =
                thread.join().map_err(|_| anyhow!("a client panicked"))??;
            adds.extend(added);
            removes.extend(removed);
            latencies.extend(mine);
            writes_made += wrote;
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
        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times.get(times.len() / 2).copied().unwrap_or(f64::NAN)
        };
        Ok(Measured {
            add_p50: median(adds),
            remove_p50: median(removes),
            per_second: latencies.len() as f64 / elapsed,
            p50: at(0.5),
            p99: at(0.99),
            mebibytes,
            cpu: (after.0 - before.0) / latencies.len().max(1) as f64,
            kib_a_write: (after.1 - before.1) / 1024.0 / writes_made as f64,
            flushes_a_write: (after.2 - before.2) / writes_made as f64,
            errors,
            first_error,
        })
    })
}

/// Place one order in every database, require them to show it alike, remove it
/// and require it gone.
fn same_writes(servers: &Servers, postgres: &Postgres, keys: &Keys) -> Result<()> {
    let embedded = Sqlite::open_with(servers.sqlite, "")?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let owl = owl_client::Client::builder(servers.http).build();
    let mut targets = vec![Target::Binary, Target::Postgres, Target::Sqlite];
    if servers.mongo.is_some() {
        targets.push(Target::Mongo(true));
    }
    let mut connections = targets.iter().map(|target| connect(*target, servers)).collect::<Result<Vec<_>>>()?;
    let mongo = servers.mongo.map(|uri| Mongo::connect(uri, true)).transpose()?;
    let id = new_order();
    let request = place(&mut Random(7), keys, &id);
    for connection in &mut connections {
        connection.run(&request).context("placing an order")?;
    }
    for present in [true, false] {
        let mut answer: Vec<Json> = runtime.block_on(owl.query(ORDER, json!({ "p1": id })))?;
        answer.iter_mut().for_each(with_zulu);
        anyhow::ensure!(answer.len() == usize::from(present), "Owl holds {} of the order", answer.len());
        let quoted = format!("'{id}'");
        let mut others = vec![
            ("PostgreSQL", postgres.query(order_sql().replace("$1", &quoted).trim_end().trim_end_matches(';'))?),
            ("SQLite", embedded.query(sqlite_order_sql().replace("$1", &quoted).trim_end().trim_end_matches(';'))?),
        ];
        if let Some(mongo) = &mongo {
            others.push(("MongoDB", mongo.answer(0, &[&id])?));
        }
        for (name, theirs) in others {
            if let Some(difference) = first_difference(&answer, &theirs) {
                return Err(anyhow!("an order placed: {}", difference.replace("SQLite", name)));
            }
        }
        if present {
            for connection in &mut connections {
                connection.run(&Request::new(REMOVE_ORDER, vec![&id])).context("removing an order")?;
            }
        }
    }
    Ok(())
}

/// Require the three reads to answer alike for a few keys before any of them
/// is timed.
fn same_answers(servers: &Servers, postgres: &Postgres, keys: &Keys) -> Result<()> {
    let embedded = Sqlite::open_with(servers.sqlite, "")?;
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
            let theirs = match statement {
                0 => sqlite_order_sql().replace("$1", &format!("'{order}'")),
                _ => sql.clone(),
            };
            let theirs = embedded.query(theirs.trim_end().trim_end_matches(';'))?;
            if let Some(difference) = first_difference(&answer, &theirs) {
                return Err(anyhow!("{oql}: {difference}"));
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
    embedded: &Path,
    clients: &[usize],
    (seconds, pause): (u64, u64),
    (only_mixes, only_servers): (&[String], &[String]),
) -> Result<()> {
    let server = serve(data)?;
    let servers = Servers { http: &server.http, binary: server.binary, postgres: connection, mongo: mongodb, sqlite: embedded };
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
        sqlite: loaded(),
        orders: dataset.orders.iter().map(|order| order.id.to_string()).collect(),
        customers: dataset.customers.iter().map(|customer| customer.id.to_string()).collect(),
        statuses,
        buyers: dataset.customers.iter().map(|c| (c.name.clone(), c.country.to_string())).collect(),
        products: dataset.products.iter().map(|p| p.id.clone()).collect(),
        names: dataset.products.iter().map(|p| p.name.clone()).collect(),
        times: dataset.orders.iter().take(1000).map(|o| o.placed.clone()).collect(),
    };
    same_answers(&servers, postgres, &keys)?;
    same_writes(&servers, postgres, &keys)?;
    let directory: String = postgres.setting("data_directory")?;
    let postmaster: u32 = std::fs::read_to_string(Path::new(&directory).join("postmaster.pid"))
        .context("the PostgreSQL server must run on this machine, as this user")?
        .lines()
        .next()
        .and_then(|line| line.trim().parse().ok())
        .context("reading postmaster.pid")?;
    println!("PostgreSQL: {}", postgres.settings()?);
    let mut mongod = 0;
    let mut targets = vec![("Owl HTTP", Target::Http), ("Owl bin", Target::Binary), ("SQLite", Target::Sqlite), ("PostgreSQL", Target::Postgres)];
    if let Some(uri) = mongodb {
        let (process, settings) = Mongo::connect(uri, true)?.server()?;
        println!("MongoDB: {settings}");
        mongod = process;
        targets.push(("MongoDB", Target::Mongo(true)));
        targets.push(("Mongo j:0", Target::Mongo(false)));
    }
    println!();
    println!(
        "{:<10} {:>7} {:<10} {:>10} {:>9} {:>9} {:>8} {:>8} {:>8} {:>8} {:>6} {:>6} {:>8} {:>8}",
        "mix", "clients", "server", "req/s", "p50 ms", "p99 ms", "MiB", "cpu µs", "KiB/wr", "flush/wr", "errors", "slowed",
        "add ms", "del ms"
    );
    let wanted = |only: &[String], name: &str| only.is_empty() || only.iter().any(|one| one == name);
    for name in only_servers {
        if !targets.iter().any(|(target, _)| target == name) {
            bail!("no server is called {name:?}");
        }
    }
    targets.retain(|(name, _)| wanted(only_servers, name));
    // Every read before any write, so that the reads see the rows as loaded.
    let mixes = [("reads", Mix::Reads(0)), ("10% write", Mix::Reads(10)), ("writes", Mix::Reads(100)),
                 ("add+remove", Mix::AddRemove)];
    for name in only_mixes {
        if !mixes.iter().any(|(mix, _)| mix == name) {
            bail!("no mix is called {name:?}");
        }
    }
    for (mix, requests) in mixes {
        if !wanted(only_mixes, mix) {
            continue;
        }
        for &count in clients {
            for &(name, target) in &targets {
                // So that no cell is charged for what the last left unwritten.
                std::process::Command::new("sync").status()?;
                std::thread::sleep(Duration::from_secs(pause));
                let before = slowed();
                let measured = drive(
                    target,
                    &servers,
                    &keys,
                    count,
                    requests,
                    Duration::from_secs(2),
                    Duration::from_secs(seconds),
                    &[server.process.id()],
                    postmaster,
                    mongod,
                )?;
                println!(
                    "{mix:<10} {count:>7} {name:<10} {:>10.0} {:>9.3} {:>9.3} {:>8.0} {:>8.0} {:>8} {:>8} {:>6} {:>6} {:>8} {:>8}",
                    measured.per_second, measured.p50, measured.p99, measured.mebibytes, measured.cpu,
                    per_write(measured.kib_a_write), per_write(measured.flushes_a_write), measured.errors, slowed() - before,
                    milliseconds(measured.add_p50), milliseconds(measured.remove_p50)
                );
                if let Some(error) = measured.first_error {
                    println!("    first error: {error}");
                }
            }
        }
    }
    Ok(())
}
