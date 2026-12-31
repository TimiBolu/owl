//! Checks that the systems answer the reads alike, then times them.

use crate::graph::{Graph, Random};
use crate::dgraph::DgraphServer;
use crate::mongo::{Model, MongoServer};
use crate::neo4j::Neo4jServer;
use crate::reads::{Read, READS};
use crate::sqlite::SqliteFile;
use crate::systems::{OwlServer, PostgresServer, Rows, System};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fmt::Write;
use std::time::{Duration, Instant};

/// The hundred requests, the same for every system, are asked in turn.
const REQUESTS: usize = 100;

pub struct Settings {
    pub people: u32,
    pub follows: usize,
    /// People asked about in checking each read, of each size.
    pub checks: usize,
    pub rounds: usize,
    /// How long each form of each read is asked for in a round.
    pub time: Duration,
    /// Only the reads of these names, where any are given.
    pub only: Vec<String>,
    /// Only the systems whose names begin with one of these, where any are
    /// given.
    pub systems: Vec<String>,
}

impl Settings {
    fn reads(&self) -> impl Iterator<Item = (usize, &'static Read)> + '_ {
        let wanted = |read: &Read| self.only.is_empty() || self.only.iter().any(|name| name == read.name);
        READS.iter().enumerate().filter(move |(_, read)| wanted(read))
    }
}

pub fn median(times: &mut [f64]) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

/// Whether an answer is as right as the expected one, though it chose others
/// among people of equal counts: the same counts, for different people, and
/// each the true one.
fn differs_only_in_ties(graph: &Graph, person: u32, answer: &Rows, expected: &Rows) -> bool {
    let counts = |rows: &Rows| rows.iter().map(|row| row[1].clone()).collect::<Vec<_>>();
    let truth = graph.followed_by_theirs(person);
    let mut seen = HashSet::new();
    counts(answer) == counts(expected)
        && answer.iter().all(|row| {
            let followed = row[0].parse::<u32>().ok();
            seen.insert(&row[0]) && followed.and_then(|one| truth.get(&one)).is_some_and(|by| by.to_string() == row[1])
        })
}

fn check(systems: &mut [Box<dyn System>], graph: &Graph, settings: &Settings) -> Result<()> {
    let checks = settings.checks;
    let mut random = Random(77);
    for (at, read) in settings.reads() {
        let mut rows = 0;
        for asked in 0..checks * 2 {
            let people = read.people(graph, asked % 2 == 1, &mut random);
            let mut expected = None;
            for system in systems.iter_mut() {
                for (form, (file, _)) in system.forms(read).iter().enumerate() {
                    let answer = system.answer(at, form, &people).with_context(|| file.to_string())?;
                    match &expected {
                        None => {
                            rows += answer.len();
                            expected = Some((*file, answer));
                        }
                        Some((_, theirs)) if *theirs == answer => {}
                        Some((_, theirs))
                            if read.name == "r7"
                                && !system.orders_ties()
                                && differs_only_in_ties(graph, people[0], &answer, theirs) => {}
                        Some((first, theirs)) => bail!(
                            "{file} and {first} differ about {people:?}: {:?} and {:?}",
                            answer.iter().take(12).collect::<Vec<_>>(),
                            theirs.iter().take(12).collect::<Vec<_>>()
                        ),
                    }
                }
            }
        }
        println!("{} {}: alike for {} askings, {rows} rows", read.name, read.question, checks * 2);
    }
    Ok(())
}

fn time(system: &mut dyn System, read: usize, form: usize, requests: &[Vec<u32>], time: Duration) -> Result<f64> {
    let mut times = Vec::new();
    let began = Instant::now();
    // Each request at least once, unless they are very slow.
    while began.elapsed() < time || (times.len() < requests.len() && began.elapsed() < time * 5) {
        let people = &requests[times.len() % requests.len()];
        let asked = Instant::now();
        system.ask(read, form, people)?;
        times.push(asked.elapsed().as_secs_f64() * 1e3);
    }
    Ok(median(&mut times))
}

/// Ask until two readings running agree within a twentieth, or for ten
/// readings.
fn settle(system: &mut dyn System, read: usize, form: usize, requests: &[Vec<u32>], one: Duration) -> Result<()> {
    let mut last = time(system, read, form, requests, one)?;
    for _ in 0..10 {
        let next = time(system, read, form, requests, one)?;
        if (next - last).abs() <= last * 0.05 {
            break;
        }
        last = next;
    }
    Ok(())
}

/// Ask every read in every form, over and over, until three times more makes
/// them no faster than 3% on average. Java compiles what it runs often, and
/// until it has, the first reads asked would look the slowest.
fn warm(system: &mut dyn System, graph: &Graph, settings: &Settings) -> Result<()> {
    let began = Instant::now();
    let mut random = Random(4_242);
    let mut asked = Vec::new();
    for (at, read) in settings.reads() {
        for many in [false, true] {
            let requests: Vec<_> = (0..REQUESTS).map(|_| read.people(graph, many, &mut random)).collect();
            asked.extend((0..system.forms(read).len()).map(|form| (at, form, requests.clone())));
        }
    }
    let mut passes: Vec<f64> = Vec::new();
    while passes.len() < 30 {
        let mut logarithms = 0.0;
        for (read, form, requests) in &asked {
            logarithms += time(system, *read, *form, requests, Duration::from_millis(100))?.ln();
        }
        passes.push((logarithms / asked.len() as f64).exp());
        if passes.len() > 3 && passes[passes.len() - 1] > passes[passes.len() - 4] * 0.97 {
            break;
        }
    }
    println!(
        "{} warm after {} passes and {:.0} s: {:.3} ms on average at first, {:.3} at last",
        system.name(),
        passes.len(),
        began.elapsed().as_secs_f64(),
        passes[0],
        passes[passes.len() - 1]
    );
    Ok(())
}

/// The speed in GHz of the core that now runs fastest: this laptop slows as
/// it heats, and a system asked while it was hot would seem slower.
pub fn clock() -> f64 {
    let speed = |core: usize| {
        let path = format!("/sys/devices/system/cpu/cpu{core}/cpufreq/scaling_cur_freq");
        std::fs::read_to_string(path).ok()?.trim().parse::<f64>().ok()
    };
    (0..256).map_while(speed).fold(0.0, f64::max) / 1e6
}

pub fn run(settings: &Settings) -> Result<()> {
    let folder = storefront::scratch()?;
    let graph = Graph::new(settings.people, settings.follows);
    println!("{} people, {} follows", graph.people, graph.follows.len());
    // One server for every way it is asked to keep the graph.
    let started = std::cell::OnceCell::new();
    let mongo = || -> Result<_> {
        if started.get().is_none() {
            let _ = started.set(MongoServer::start()?);
        }
        Ok(started.get().expect("it was just set").clone())
    };
    type Load<'a> = &'a dyn Fn() -> Result<Box<dyn System>>;
    let loads: [(&str, Load); 7] = [
        ("Owl", &|| Ok(Box::new(OwlServer::load(folder.path(), &graph)?))),
        ("PostgreSQL", &|| Ok(Box::new(PostgresServer::load(&graph)?))),
        ("SQLite", &|| Ok(Box::new(SqliteFile::load(folder.path(), &graph)?))),
        ("MongoDB lists", &|| Ok(Box::new(MongoServer::load(&mongo()?, Model::Lists, &graph)?))),
        ("MongoDB follows", &|| Ok(Box::new(MongoServer::load(&mongo()?, Model::Follows, &graph)?))),
        ("Neo4j", &|| Ok(Box::new(Neo4jServer::load(&graph)?))),
        ("Dgraph", &|| Ok(Box::new(DgraphServer::load(&graph, "filesystem")?))),
    ];
    let mut systems: Vec<Box<dyn System>> = Vec::new();
    for (name, load) in loads {
        let wanted = |given: &String| name.to_lowercase().starts_with(&given.to_lowercase());
        if settings.systems.is_empty() || settings.systems.iter().any(wanted) {
            let began = Instant::now();
            systems.push(load().with_context(|| name)?);
            println!("{name} loaded in {:.1} s", began.elapsed().as_secs_f64());
        }
    }
    println!();

    check(&mut systems, &graph, settings)?;
    if settings.rounds == 0 {
        return Ok(());
    }

    println!();
    for system in &mut systems {
        warm(system.as_mut(), &graph, settings)?;
    }
    println!("\nmilliseconds, the median of each round's median, and the lowest and highest");
    let mut clocks: Vec<Vec<f64>> = vec![Vec::new(); systems.len()];
    let mut summary = String::new();
    for many in [false, true] {
        let title = format!("people of {} follows", if many { "many" } else { "few" });
        println!("\nabout {title}");
        let names: Vec<_> = systems.iter().map(|system| system.name()).collect();
        writeln!(summary, "\n| {title} | {} |\n|---|{}", names.join(" | "), "---:|".repeat(names.len()))?;
        for (at, read) in settings.reads() {
            let mut random = Random(4_242);
            let requests: Vec<_> = (0..REQUESTS).map(|_| read.people(&graph, many, &mut random)).collect();
            // A way of asking, and its median in each round.
            struct Way {
                system: usize,
                form: usize,
                relaxed: bool,
                medians: Vec<f64>,
            }
            let mut ways = Vec::new();
            for (system, asked) in systems.iter_mut().enumerate() {
                let relaxes = asked.relax(false);
                for form in 0..asked.forms(read).len() {
                    settle(asked.as_mut(), at, form, &requests, settings.time)?;
                    ways.push(Way { system, form, relaxed: false, medians: Vec::new() });
                    if relaxes {
                        ways.push(Way { system, form, relaxed: true, medians: Vec::new() });
                    }
                }
            }
            for round in 0..settings.rounds {
                // Every other round goes backwards, so that none is always
                // asked when the machine is hottest.
                let mut order: Vec<_> = ways.iter_mut().collect();
                if round % 2 == 1 {
                    order.reverse();
                }
                for way in order {
                    let system = systems[way.system].as_mut();
                    system.relax(way.relaxed);
                    way.medians.push(time(system, at, way.form, &requests, settings.time)?);
                    clocks[way.system].push(clock());
                }
            }
            println!("{} {}", read.name, read.question);
            let mut best = vec![f64::INFINITY; systems.len()];
            for way in &mut ways {
                let middle = median(&mut way.medians);
                let system = &systems[way.system];
                println!(
                    "    {:<11} {:<28} {:<8} {middle:>9.3}  ({:.3} to {:.3})",
                    system.name(),
                    system.forms(read)[way.form].0,
                    if way.relaxed { "relaxed" } else { "" },
                    way.medians[0],
                    way.medians[way.medians.len() - 1]
                );
                if !way.relaxed {
                    best[way.system] = best[way.system].min(middle);
                }
            }
            let best: Vec<_> = best.iter().map(|best| format!("{best:.3}")).collect();
            writeln!(summary, "| {} {} | {} |", read.name, read.question, best.join(" | "))?;
        }
    }
    println!("\nthe faster form of each, none of them relaxed\n{summary}");
    for (system, clocks) in systems.iter().zip(&mut clocks) {
        let middle = median(clocks);
        println!("{:<11} fastest core at {middle:.2} GHz, {:.2} to {:.2}", system.name(), clocks[0], clocks[clocks.len() - 1]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_true_answer_passes_for_one_that_differs_in_ties() {
        let graph = Graph::new(500, 5_000);
        let person = graph.following_many[0];
        let mut everyone: Vec<_> = graph.followed_by_theirs(person).into_iter().collect();
        everyone.sort_by_key(|(followed, by)| (std::cmp::Reverse(*by), *followed));
        let rows = |people: &[(u32, u32)]| -> Rows {
            people.iter().map(|(followed, by)| vec![followed.to_string(), by.to_string()]).collect()
        };
        let expected = rows(&everyone[..10]);
        let passes = |answer: &Rows| differs_only_in_ties(&graph, person, answer, &expected);
        // The people of one count the other way round.
        let mut turned = everyone.clone();
        turned.sort_by_key(|(followed, by)| (std::cmp::Reverse(*by), std::cmp::Reverse(*followed)));
        let turned = rows(&turned[..10]);
        assert_ne!(turned, expected);
        assert!(passes(&turned));
        // One left out, one twice, and one with another's count.
        assert!(!passes(&expected[..9].to_vec()));
        let mut twice = expected.clone();
        twice[9] = twice[8].clone();
        assert!(!passes(&twice));
        let mut wrong = expected.clone();
        wrong[0][0] = everyone[everyone.len() - 1].0.to_string();
        assert!(!passes(&wrong));
    }
}
