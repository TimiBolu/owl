//! Checks that the systems answer the reads alike, then times them.

use crate::graph::{Graph, Random};
use crate::reads::{Read, READS};
use crate::systems::{OwlServer, PostgresServer, System};
use anyhow::{bail, Context, Result};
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
}

impl Settings {
    fn reads(&self) -> impl Iterator<Item = (usize, &'static Read)> + '_ {
        let wanted = |read: &Read| self.only.is_empty() || self.only.iter().any(|name| name == read.name);
        READS.iter().enumerate().filter(move |(_, read)| wanted(read))
    }
}

/// A read's median in milliseconds, for each form and round.
type Medians = Vec<Vec<f64>>;

fn median(times: &mut [f64]) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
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
                        Some((first, theirs)) if *theirs != answer => bail!(
                            "{file} and {first} differ about {people:?}: {:?} and {:?}",
                            answer.iter().take(12).collect::<Vec<_>>(),
                            theirs.iter().take(12).collect::<Vec<_>>()
                        ),
                        Some(_) => {}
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

pub fn run(settings: &Settings) -> Result<()> {
    let folder = storefront::scratch()?;
    let graph = Graph::new(settings.people, settings.follows);
    println!("{} people, {} follows", graph.people, graph.follows.len());
    let began = Instant::now();
    let mut systems: Vec<Box<dyn System>> = vec![Box::new(OwlServer::load(folder.path(), &graph)?)];
    println!("Owl loaded in {:.1} s", began.elapsed().as_secs_f64());
    let began = Instant::now();
    systems.push(Box::new(PostgresServer::load(&graph)?));
    println!("PostgreSQL loaded in {:.1} s\n", began.elapsed().as_secs_f64());

    check(&mut systems, &graph, settings)?;
    if settings.rounds == 0 {
        return Ok(());
    }

    println!("\nmilliseconds, the median of each round's median, and the lowest and highest");
    for many in [false, true] {
        println!("\nabout people of {} follows", if many { "many" } else { "few" });
        for (at, read) in settings.reads() {
            let mut random = Random(4_242);
            let requests: Vec<_> = (0..REQUESTS).map(|_| read.people(&graph, many, &mut random)).collect();
            let mut medians: Vec<Medians> =
                systems.iter().map(|system| vec![Vec::new(); system.forms(read).len()]).collect();
            for _ in 0..settings.rounds {
                for (system, medians) in systems.iter_mut().zip(&mut medians) {
                    for (form, medians) in medians.iter_mut().enumerate() {
                        medians.push(time(system.as_mut(), at, form, &requests, settings.time)?);
                    }
                }
            }
            println!("{} {}", read.name, read.question);
            for (system, medians) in systems.iter().zip(&mut medians) {
                for ((file, _), medians) in system.forms(read).iter().zip(medians) {
                    let middle = median(medians);
                    println!(
                        "    {:<11} {:<30} {middle:>9.3}  ({:.3} to {:.3})",
                        system.name(),
                        file,
                        medians[0],
                        medians[medians.len() - 1]
                    );
                }
            }
        }
    }
    Ok(())
}
