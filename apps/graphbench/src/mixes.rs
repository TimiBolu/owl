//! Writes one client at a time, then reads and writes mixed for many. What
//! each system holds is compared with what it was told, before anything is
//! timed and again when all is done.

use crate::compare::{clock, median};
use crate::dgraph::DgraphServer;
use crate::graph::{name, Graph, Random};
use crate::mongo::{Model, MongoClient, MongoServer};
use crate::neo4j::Neo4jServer;
use crate::sqlite::{SqliteClient, SqliteFile};
use crate::systems::{OwlServer, PostgresServer};
use crate::writes::{Change, Client, DgraphClient, Neo4jClient, OwlClient, PostgresClient, State, MIXED};
use anyhow::{bail, ensure, Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};
use storefront::load::machine;

/// The people are dealt out in this many shares. Only the client holding a
/// share changes what its people follow, or their names, so that the graph at
/// the end does not depend on who came first. Clients do meet at the people
/// followed.
const SHARES: usize = 64;

/// What the people of one share should follow and be called.
struct Share {
    number: usize,
    follows: Vec<(u32, u32, i64)>,
    held: HashSet<(u32, u32)>,
    names: HashMap<u32, String>,
    /// Changes made so far, for times and names never used before.
    made: i64,
}

impl Share {
    fn deal(graph: &Graph) -> Vec<Mutex<Share>> {
        let share = |number| Share {
            number,
            follows: Vec::new(),
            held: HashSet::new(),
            names: HashMap::new(),
            made: 0,
        };
        let mut shares: Vec<Share> = (0..SHARES).map(share).collect();
        for follow in &graph.follows {
            let share = &mut shares[follow.follower as usize % SHARES];
            share.follows.push((follow.follower, follow.followed, follow.at));
            share.held.insert((follow.follower, follow.followed));
        }
        shares.into_iter().map(Mutex::new).collect()
    }

    fn person(&self, graph: &Graph, random: &mut Random) -> u32 {
        loop {
            let person = random.below(graph.people as usize / SHARES + 1) * SHARES + self.number;
            if (1..=graph.people as usize).contains(&person) {
                return person as u32;
            }
        }
    }

    /// Changes of one kind that have not been made. Those who follow many
    /// follow more, and the followed are chosen as often as they are followed.
    fn change(&mut self, graph: &Graph, random: &mut Random, kind: Kind, count: usize) -> Vec<Change> {
        let mut changes = Vec::with_capacity(count);
        let mut named = HashSet::new();
        while changes.len() < count {
            self.made += 1;
            match kind {
                Kind::Follow => {
                    let follower = match self.follows.len() {
                        0 => self.person(graph, random),
                        many => self.follows[random.below(many)].0,
                    };
                    let followed = graph.follows[random.below(graph.follows.len())].followed;
                    if follower == followed || !self.held.insert((follower, followed)) {
                        continue;
                    }
                    let at = 1_800_000_000_000 + self.made * SHARES as i64 + self.number as i64;
                    self.follows.push((follower, followed, at));
                    changes.push(Change::Follow { follower, followed, at });
                }
                Kind::Unfollow => {
                    assert!(!self.follows.is_empty(), "nobody is left to unfollow");
                    let at = random.below(self.follows.len());
                    let (follower, followed, _) = self.follows.swap_remove(at);
                    self.held.remove(&(follower, followed));
                    changes.push(Change::Unfollow { follower, followed });
                }
                Kind::Rename => {
                    let person = self.person(graph, random);
                    if named.insert(person) {
                        let name = format!("{} {}", name(person), self.made);
                        self.names.insert(person, name.clone());
                        changes.push(Change::Rename { person, name });
                    }
                }
            }
        }
        changes
    }
}

fn expected(graph: &Graph, shares: &[Mutex<Share>]) -> State {
    let mut state = State::default();
    let mut names: Vec<String> = (0..=graph.people).map(name).collect();
    let mut followers = vec![0; graph.people as usize + 1];
    for share in shares {
        let share = share.lock().unwrap();
        for follow in &share.follows {
            followers[follow.1 as usize] += 1;
            state.follows.push(*follow);
        }
        for (person, name) in &share.names {
            names[*person as usize] = name.clone();
        }
    }
    state.follows.sort_unstable();
    state.people =
        (1..=graph.people).map(|p| (p, std::mem::take(&mut names[p as usize]), followers[p as usize])).collect();
    state
}

fn same(expected: &State, mut found: State) -> Result<()> {
    found.follows.sort_unstable();
    found.people.sort_unstable();
    if let Some((theirs, ours)) = found.follows.iter().zip(&expected.follows).find(|(theirs, ours)| theirs != ours) {
        bail!("it holds the follow {theirs:?} where {ours:?} was expected");
    }
    ensure!(
        found.follows.len() == expected.follows.len(),
        "it holds {} follows, not {}",
        found.follows.len(),
        expected.follows.len()
    );
    if let Some((theirs, ours)) = found.people.iter().zip(&expected.people).find(|(theirs, ours)| theirs != ours) {
        bail!("it holds the person {theirs:?} where {ours:?} was expected");
    }
    ensure!(found.people.len() == expected.people.len(), "it holds {} people", found.people.len());
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Follow,
    Unfollow,
    Rename,
}

#[derive(Clone, Copy)]
enum Work {
    /// Commits of one kind and so many changes.
    Only(Kind, usize),
    /// So many writes in a thousand requests, the rest reads.
    Mix(usize),
}

struct Cell {
    name: &'static str,
    clients: usize,
    work: Work,
}

/// Rows a cell of one kind may change, so that the graph stays the size it is.
const MOST: usize = 40_000;

fn cells() -> Vec<Cell> {
    let one = |name, kind, batch| Cell { name, clients: 1, work: Work::Only(kind, batch) };
    // Each unfollow comes after as many follows.
    let mut cells = vec![
        one("follow", Kind::Follow, 1),
        one("unfollow", Kind::Unfollow, 1),
        one("change a person", Kind::Rename, 1),
        one("follow, 100", Kind::Follow, 100),
        one("unfollow, 100", Kind::Unfollow, 100),
        one("change, 100", Kind::Rename, 100),
    ];
    for (name, writes) in [("reads", 0), ("0.2% writes", 2), ("31% writes", 310), ("writes", 1000)] {
        cells.extend([1, 8, 64].map(|clients| Cell { name, clients, work: Work::Mix(writes) }));
    }
    cells
}

/// What one client saw.
#[derive(Default)]
struct Seen {
    /// Milliseconds that reads took, those of two hops, and writes.
    reads: Vec<f64>,
    hops: Vec<f64>,
    writes: Vec<f64>,
    seconds: f64,
    again: usize,
    /// The machine's counters over the time measured, from the first client.
    machine: Option<[f64; 3]>,
}

#[derive(Default, Clone)]
struct Figures {
    requests: f64,
    read: f64,
    read_worst: f64,
    hops: f64,
    write: f64,
    write_worst: f64,
    cpu: f64,
    flushes: f64,
    kib: f64,
    again: f64,
}

/// A system as it is set: how to connect to it, and what it should hold.
struct Asked<'a> {
    name: &'static str,
    connect: Box<dyn Fn() -> Result<Box<dyn Client>> + Sync + 'a>,
    /// Which of the graphs it changes: the relaxed setting may share one.
    shares: usize,
}

fn one_client(
    client: &mut dyn Client,
    graph: &Graph,
    shares: &[Mutex<Share>],
    number: usize,
    cell: &Cell,
    (warm, time): (Duration, Duration),
) -> Result<Seen> {
    let mut mine: Vec<_> =
        shares.iter().skip(number).step_by(cell.clients).map(|share| share.lock().unwrap()).collect();
    // Never the same requests twice in a run, or a follow would be a repeat.
    let seed = mine.iter().map(|share| share.made as u64).sum::<u64>();
    let mut random = Random(0x9E37_79B9_7F4A_7C15 ^ (seed << 16) ^ (number as u64 + 1));
    let mut seen = Seen::default();
    let (mut rows, mut measuring) = (0, None);
    let limit = match cell.work {
        // Back to as many as there were at first, whatever was added since.
        Work::Only(Kind::Unfollow, batch) => {
            let held: usize = mine.iter().map(|share| share.follows.len()).sum();
            held.saturating_sub(graph.follows.len()).max(batch * 20)
        }
        Work::Only(..) => MOST,
        Work::Mix(_) => usize::MAX,
    };
    let start = Instant::now();
    loop {
        if measuring.is_none() && (start.elapsed() >= warm || rows >= limit / 5) {
            measuring = Some((Instant::now(), (number == 0).then(machine)));
        }
        if measuring.is_some_and(|(since, _)| since.elapsed() >= time || rows >= limit) {
            break;
        }
        let write = match cell.work {
            Work::Only(kind, batch) => Some((kind, batch)),
            Work::Mix(writes) if random.below(1000) < writes => Some(match random.below(20) {
                0..=6 => (Kind::Follow, 1),
                7..=13 => (Kind::Unfollow, 1),
                _ => (Kind::Rename, 1),
            }),
            Work::Mix(_) => None,
        };
        if let Some((kind, batch)) = write {
            let of = match kind {
                // From whoever has the most, so that no share runs out.
                Kind::Unfollow if batch > 1 => {
                    (0..mine.len()).max_by_key(|at| mine[*at].follows.len()).context("no share")?
                }
                _ => random.below(mine.len()),
            };
            let changes = mine[of].change(graph, &mut random, kind, batch);
            let asked = Instant::now();
            let again = client.write(&changes)?;
            if measuring.is_some() {
                seen.writes.push(asked.elapsed().as_secs_f64() * 1e3);
                seen.again += again;
            }
            rows += batch;
        } else {
            let person = 1 + random.below(graph.people as usize) as u32;
            // As LinkBench has it, half the reads list who somebody follows.
            let read = match random.below(20) {
                0..=4 => 0,
                5..=14 => 1,
                15..=17 => 2,
                _ => 3,
            };
            let asked = Instant::now();
            client.read(read, person)?;
            if measuring.is_some() {
                let took = asked.elapsed().as_secs_f64() * 1e3;
                seen.reads.push(took);
                if read == 3 {
                    seen.hops.push(took);
                }
            }
        }
    }
    let (since, before) = measuring.context("nothing was measured")?;
    seen.seconds = since.elapsed().as_secs_f64();
    seen.machine = before.map(|before| {
        let after = machine();
        [after.0 - before.0, after.1 - before.1, after.2 - before.2]
    });
    Ok(seen)
}

fn run_cell(
    asked: &Asked,
    graph: &Graph,
    shares: &[Mutex<Share>],
    cell: &Cell,
    time: (Duration, Duration),
) -> Result<Figures> {
    let ready = Barrier::new(cell.clients);
    let seen: Vec<Seen> = std::thread::scope(|scope| {
        let clients: Vec<_> = (0..cell.clients)
            .map(|number| {
                let ready = &ready;
                scope.spawn(move || {
                    let client = (asked.connect)();
                    ready.wait();
                    one_client(client?.as_mut(), graph, shares, number, cell, time)
                })
            })
            .collect();
        clients.into_iter().map(|client| client.join().expect("a client panicked")).collect::<Result<_>>()
    })?;
    let of = |pick: fn(&Seen) -> &Vec<f64>, share: f64| {
        let mut all: Vec<f64> = seen.iter().flat_map(|seen| pick(seen).iter().copied()).collect();
        all.sort_by(f64::total_cmp);
        all.get((all.len() as f64 * share) as usize).copied().unwrap_or(f64::NAN)
    };
    let count = |seen: &Seen| (seen.reads.len() + seen.writes.len()) as f64;
    let requests: f64 = seen.iter().map(|seen| count(seen) / seen.seconds).sum();
    let commits: f64 = seen.iter().map(|seen| seen.writes.len() as f64 / seen.seconds).sum();
    let [cpu, bytes, flushes] = seen[0].machine.context("the first client counted nothing")?;
    let seconds = seen[0].seconds;
    let batch = if let Work::Only(_, batch) = cell.work { batch as f64 } else { 1.0 };
    Ok(Figures {
        requests: requests * batch,
        read: of(|seen| &seen.reads, 0.5),
        read_worst: of(|seen| &seen.reads, 0.99),
        hops: of(|seen| &seen.hops, 0.5),
        write: of(|seen| &seen.writes, 0.5),
        write_worst: of(|seen| &seen.writes, 0.99),
        cpu: cpu / seconds / (requests * batch),
        flushes: flushes / seconds / commits,
        kib: bytes / seconds / commits / 1024.0,
        again: seen.iter().map(|seen| seen.again as f64 / seen.seconds).sum::<f64>() / commits,
    })
}

/// Read everything once, so that no system is timed while it brings rows into
/// memory, or tidies what a load left behind when that is first read.
fn read_all(asked: &Asked, graph: &Graph) -> Result<()> {
    let began = Instant::now();
    const CLIENTS: usize = 32;
    std::thread::scope(|scope| {
        let clients: Vec<_> = (0..CLIENTS)
            .map(|number| {
                scope.spawn(move || {
                    let mut client = (asked.connect)()?;
                    for person in (1..=graph.people).skip(number).step_by(CLIENTS) {
                        for read in 0..MIXED {
                            client.read(read, person)?;
                        }
                    }
                    anyhow::Ok(())
                })
            })
            .collect();
        clients.into_iter().try_for_each(|client| client.join().expect("a client panicked"))
    })
    .with_context(|| asked.name)?;
    println!("{} read through in {:.0} s", asked.name, began.elapsed().as_secs_f64());
    Ok(())
}

/// Do all the cells, briefly, over and over until three times more makes them
/// no faster than 3% on average.
fn warm(asked: &Asked, graph: &Graph, shares: &[Mutex<Share>], cells: &[Cell]) -> Result<()> {
    let began = Instant::now();
    let mut passes: Vec<f64> = Vec::new();
    let short = Duration::from_millis(300);
    while passes.len() < 25 && !(passes.len() > 3 && passes[passes.len() - 1] < passes[passes.len() - 4] * 1.03) {
        let mut logarithms = 0.0;
        for cell in cells {
            let figures = run_cell(asked, graph, shares, cell, (Duration::ZERO, short))
                .with_context(|| format!("{}, {} for {}", asked.name, cell.name, cell.clients))?;
            logarithms += figures.requests.ln();
        }
        passes.push((logarithms / cells.len() as f64).exp());
    }
    println!(
        "{} warm after {} passes and {:.0} s: {:.0} requests a second on average at first, {:.0} at last",
        asked.name,
        passes.len(),
        began.elapsed().as_secs_f64(),
        passes[0],
        passes[passes.len() - 1]
    );
    Ok(())
}

pub struct Settings {
    pub people: u32,
    pub follows: usize,
    pub rounds: usize,
    pub time: Duration,
    /// Only the cells whose names hold one of these, where any are given.
    pub only: Vec<String>,
    pub systems: Vec<String>,
    /// Dgraph's setting is given when it starts, so both of its settings
    /// cannot be asked in one run.
    pub dgraph_relaxed: bool,
}

pub fn run(settings: &Settings) -> Result<()> {
    // Or a hundred different people of one share could not be found.
    ensure!(settings.people as usize >= SHARES * 200, "at least {} people are needed", SHARES * 200);
    let folder = storefront::scratch()?;
    let graph = Graph::new(settings.people, settings.follows);
    println!("{} people, {} follows", graph.people, graph.follows.len());
    let cells: Vec<Cell> = cells()
        .into_iter()
        .filter(|cell| settings.only.is_empty() || settings.only.iter().any(|name| cell.name.contains(name.as_str())))
        .collect();
    ensure!(!cells.is_empty(), "nothing has a name like that");
    let mut servers: Vec<Box<dyn std::any::Any>> = Vec::new();
    let mut graphs: Vec<Vec<Mutex<Share>>> = Vec::new();
    let mut systems: Vec<Asked> = Vec::new();
    let mut mongo = None;
    for system in ["owl", "postgres", "sqlite", "mongodb-lists", "mongodb-follows", "neo4j", "dgraph"] {
        if !settings.systems.is_empty() && !settings.systems.iter().any(|wanted| system.starts_with(wanted.as_str())) {
            continue;
        }
        let began = Instant::now();
        let shares = graphs.len();
        graphs.push(Share::deal(&graph));
        let mut add = |name, connect| systems.push(Asked { name, connect, shares });
        match system {
            "owl" => {
                let server = OwlServer::load(folder.path(), &graph)?;
                let (binary, http) = server.addresses();
                servers.push(Box::new(server));
                add("Owl", Box::new(move || Ok(Box::new(OwlClient::connect(binary, &http)?) as _)));
            }
            "postgres" => {
                servers.push(Box::new(PostgresServer::load(&graph)?));
                add("PostgreSQL", Box::new(|| Ok(Box::new(PostgresClient::connect(false)?) as _)));
                add("PostgreSQL relaxed", Box::new(|| Ok(Box::new(PostgresClient::connect(true)?) as _)));
            }
            "sqlite" => {
                let file = SqliteFile::load(folder.path(), &graph)?;
                let path = file.path().to_path_buf();
                servers.push(Box::new(file));
                let relaxed = path.clone();
                add("SQLite", Box::new(move || Ok(Box::new(SqliteClient::connect(&path, false)?) as _)));
                add("SQLite relaxed", Box::new(move || Ok(Box::new(SqliteClient::connect(&relaxed, true)?) as _)));
            }
            "mongodb-lists" | "mongodb-follows" => {
                let model = if system == "mongodb-lists" { Model::Lists } else { Model::Follows };
                if mongo.is_none() {
                    mongo = Some(MongoServer::start()?);
                }
                servers.push(Box::new(MongoServer::load(mongo.as_ref().expect("just started"), model, &graph)?));
                add(model.title(), Box::new(move || Ok(Box::new(MongoClient::connect(model, false)?) as _)));
                let relaxed = [model.title(), " relaxed"].concat().leak();
                add(relaxed, Box::new(move || Ok(Box::new(MongoClient::connect(model, true)?) as _)));
            }
            "neo4j" => {
                servers.push(Box::new(Neo4jServer::load(&graph)?));
                add("Neo4j", Box::new(|| Ok(Box::new(Neo4jClient::connect()?) as _)));
            }
            _ => {
                let relaxed = settings.dgraph_relaxed;
                let server = DgraphServer::load(&graph, if relaxed { "process" } else { "filesystem" })?;
                let before = server.before;
                servers.push(Box::new(server));
                let name = if relaxed { "Dgraph relaxed" } else { "Dgraph" };
                add(name, Box::new(move || Ok(Box::new(DgraphClient::connect(before, relaxed)?) as _)));
            }
        }
        println!("{system} loaded in {:.1} s", began.elapsed().as_secs_f64());
    }
    let check = |when: &str| -> Result<()> {
        let mut last = usize::MAX;
        for asked in &systems {
            if std::mem::replace(&mut last, asked.shares) == asked.shares {
                continue;
            }
            let expected = expected(&graph, &graphs[asked.shares]);
            same(&expected, (asked.connect)()?.state()?).with_context(|| format!("{} {when}", asked.name))?;
            println!("{} holds what it was told {when}: {} follows", asked.name, expected.follows.len());
        }
        Ok(())
    };

    check("once loaded")?;
    for asked in &systems {
        read_all(asked, &graph)?;
        warm(asked, &graph, &graphs[asked.shares], &cells)?;
    }
    check("once warm")?;

    let mut figures: Vec<Vec<Vec<Figures>>> = vec![vec![Vec::new(); systems.len()]; cells.len()];
    let mut clocks: Vec<Vec<f64>> = vec![Vec::new(); systems.len()];
    for round in 0..settings.rounds {
        for (at, cell) in cells.iter().enumerate() {
            let mut order: Vec<usize> = (0..systems.len()).collect();
            if round % 2 == 1 {
                order.reverse();
            }
            for system in order {
                let asked = &systems[system];
                // So that none is charged for what the last left unwritten.
                std::process::Command::new("sync").status()?;
                std::thread::sleep(Duration::from_secs(1));
                let time = (Duration::from_millis(500), settings.time);
                let made = run_cell(asked, &graph, &graphs[asked.shares], cell, time)
                    .with_context(|| format!("{}, {} for {}", asked.name, cell.name, cell.clients))?;
                clocks[system].push(clock());
                figures[at][system].push(made);
            }
        }
        println!("round {} done", round + 1);
    }
    println!();
    if settings.rounds > 0 {
        report(&cells, &systems, &figures);
        for (asked, clocks) in systems.iter().zip(&mut clocks) {
            println!("{:<24} fastest core at {:.2} GHz", asked.name, median(clocks));
        }
    }
    check("at the end")
}

fn report(cells: &[Cell], systems: &[Asked], figures: &[Vec<Vec<Figures>>]) {
    println!(
        "{:<16} {:>3} {:<24} {:>9} {:>19} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7} {:>7} {:>6}",
        "", "", "", "rows/s", "(low to high)", "read ms", "p99", "2 hops", "write ms", "p99", "cpu µs", "flush/w", "KiB/w", "again"
    );
    for (cell, by_system) in cells.iter().zip(figures) {
        for (asked, rounds) in systems.iter().zip(by_system) {
            let middle = |pick: fn(&Figures) -> f64| median(&mut rounds.iter().map(pick).collect::<Vec<_>>());
            let each = |pick: fn(&Figures) -> f64, places: usize| match middle(pick) {
                figure if figure.is_finite() => format!("{figure:.places$}"),
                _ => "-".to_string(),
            };
            let low = rounds.iter().map(|figures| figures.requests).fold(f64::INFINITY, f64::min);
            let high = rounds.iter().map(|figures| figures.requests).fold(0.0, f64::max);
            println!(
                "{:<16} {:>3} {:<24} {:>9.0} {:>19} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7} {:>7} {:>6}",
                cell.name,
                cell.clients,
                asked.name,
                middle(|figures| figures.requests),
                format!("({low:.0} to {high:.0})"),
                each(|figures| figures.read, 3),
                each(|figures| figures.read_worst, 3),
                each(|figures| figures.hops, 3),
                each(|figures| figures.write, 3),
                each(|figures| figures.write_worst, 3),
                each(|figures| figures.cpu, 1),
                each(|figures| figures.flushes, 2),
                each(|figures| figures.kib, 1),
                each(|figures| figures.again, 2),
            );
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_or_altered_write_is_noticed() {
        let graph = Graph::new(500, 5_000);
        let shares = Share::deal(&graph);
        let mut random = Random(7);
        let before = expected(&graph, &shares);
        assert_eq!(before.follows.len(), 5_000);
        for (at, share) in shares.iter().enumerate() {
            let mut share = share.lock().unwrap();
            share.change(&graph, &mut random, Kind::Follow, 3);
            share.change(&graph, &mut random, Kind::Unfollow, 2);
            let renamed = share.change(&graph, &mut random, Kind::Rename, 2);
            // Nobody changes the people of another's share.
            assert!(share.follows.iter().all(|follow| follow.0 as usize % SHARES == at));
            assert!(renamed
                .iter()
                .all(|change| matches!(change, Change::Rename { person, .. } if *person as usize % SHARES == at)));
        }
        let after = expected(&graph, &shares);
        assert_eq!(after.follows.len(), 5_000 + SHARES);
        let copy = || State { follows: after.follows.clone(), people: after.people.clone() };
        assert!(same(&after, copy()).is_ok());
        assert!(same(&after, before).is_err());
        let mut lost = copy();
        lost.follows.pop();
        assert!(same(&after, lost).is_err());
        let mut uncounted = copy();
        uncounted.people[3].2 += 1;
        assert!(same(&after, uncounted).is_err());
        let mut misnamed = copy();
        misnamed.people[4].1.push('x');
        assert!(same(&after, misnamed).is_err());
    }
}
