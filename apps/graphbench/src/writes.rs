//! Changes to the graph, and a client of each system that makes them and
//! asks the reads a mix has.

use crate::bolt::Bolt;
use crate::dgraph::{Dgraph, Mutation, Request};
use crate::reads::READS;
use crate::systems::owl_id;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value as Json};
use std::fmt::Write;
use std::net::{SocketAddr, TcpStream};
use storefront::wire::{Binary, Param};

pub enum Change {
    Follow { follower: u32, followed: u32, at: i64 },
    Unfollow { follower: u32, followed: u32 },
    Rename { person: u32, name: String },
}

impl Change {
    /// The place of its statement among a system's.
    pub fn kind(&self) -> usize {
        match self {
            Change::Follow { .. } => 0,
            Change::Unfollow { .. } => 1,
            Change::Rename { .. } => 2,
        }
    }
}

/// The reads a mix has are the first four, r1 to r4.
pub const MIXED: usize = 4;

/// All a system holds, in order, to be compared with what it should hold.
#[derive(Default, PartialEq)]
pub struct State {
    /// Who follows whom, and since when.
    pub follows: Vec<(u32, u32, i64)>,
    /// Each person, their name, and how many follow them, asked in reverse.
    pub people: Vec<(u32, String, i64)>,
}

pub trait Client {
    /// Ask r1 to r4, by its place among them, and wait for the whole answer.
    fn read(&mut self, read: usize, person: u32) -> Result<()>;

    /// Make changes, all of one kind, as one commit. Gives how many times it
    /// had to be made again because another client was in the way.
    fn write(&mut self, changes: &[Change]) -> Result<usize>;

    fn state(&mut self) -> Result<State>;
}

pub struct OwlClient {
    binary: Binary,
    reads: Vec<u32>,
    writes: Vec<u32>,
    /// The statements that follow and unfollow so many at once, made when
    /// first needed.
    many: [Option<(usize, u32)>; 2],
}

impl OwlClient {
    pub fn connect(address: SocketAddr) -> Result<Self> {
        let stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        let mut binary = Binary(stream);
        // r2 is quicker asked of the follows.
        let reads = [0, 1, 0, 0].iter().enumerate().map(|(read, form)| binary.prepare(READS[read].oql[*form].1));
        let reads = reads.collect::<Result<_>>()?;
        let writes = [
            include_str!("../queries/follow.oql"),
            include_str!("../queries/unfollow.oql"),
            include_str!("../queries/rename.oql"),
        ];
        let writes = writes.iter().map(|oql| binary.prepare(oql)).collect::<Result<_>>()?;
        Ok(Self { binary, reads, writes, many: [None; 2] })
    }

    /// Many changes as one commit. Follows are made and ended by one
    /// statement. OQL has none that gives many rows a different value each,
    /// so names are a statement each, sent and committed together.
    fn write_many(&mut self, changes: &[Change]) -> Result<()> {
        if let Change::Rename { .. } = changes[0] {
            let ids: Vec<String> = changes
                .iter()
                .filter_map(|change| match change {
                    Change::Rename { person, .. } => Some(owl_id(*person)),
                    _ => None,
                })
                .collect();
            let names = changes.iter().filter_map(|change| match change {
                Change::Rename { name, .. } => Some(name),
                _ => None,
            });
            let rename = self.writes[changes[0].kind()];
            let statements: Vec<_> = ids
                .iter()
                .zip(names)
                .map(|(id, name)| (rename, vec![Param::Text(id), Param::Text(name)]))
                .collect();
            return self.binary.write_together(&statements);
        }
        let mut follows = Vec::new();
        for change in changes {
            if let Change::Follow { follower, followed, .. } | Change::Unfollow { follower, followed } = change {
                let (follower, followed) = (owl_id(*follower), owl_id(*followed));
                follows.push((format!("{follower}>{followed}"), follower, followed));
            }
        }
        let kind = changes[0].kind();
        let statement = match self.many[kind] {
            Some((rows, statement)) if rows == follows.len() => statement,
            _ => {
                let oql = if kind == 0 {
                    let row = |at: usize| {
                        let at = at * 4;
                        format!("{{ id: $p{}, follower: $p{}, followed: $p{}, at: $p{} }}", at + 1, at + 2, at + 3, at + 4)
                    };
                    let rows: Vec<String> = (0..follows.len()).map(row).collect();
                    format!("follows.insert [{}]", rows.join(", "))
                } else {
                    let ids: Vec<String> = (1..=follows.len()).map(|at| format!("$p{at}")).collect();
                    format!("follows.where {{ .id in [{}] }}.delete()", ids.join(", "))
                };
                let statement = self.binary.prepare(&oql)?;
                self.many[kind] = Some((follows.len(), statement));
                statement
            }
        };
        let mut params = Vec::with_capacity(follows.len() * 4);
        for (change, (id, follower, followed)) in changes.iter().zip(&follows) {
            params.push(Param::Text(id));
            if let Change::Follow { at, .. } = change {
                params.extend([Param::Text(follower), Param::Text(followed), Param::Whole(*at)]);
            }
        }
        self.binary.write(statement, &params)
    }

    fn rows(&mut self, oql: &str) -> Result<Vec<Json>> {
        let statement = self.binary.prepare(oql)?;
        Ok(serde_json::from_slice(&self.binary.send(0x03, statement, &[])?)?)
    }
}

fn text(value: &Json) -> Result<&str> {
    value.as_str().with_context(|| format!("{value} is not text"))
}

fn whole(value: &Json) -> Result<i64> {
    value.as_i64().with_context(|| format!("{value} is not a whole number"))
}

fn person(value: &Json) -> Result<u32> {
    match value {
        Json::String(id) => Ok(id.trim_start_matches('p').parse()?),
        number => Ok(u32::try_from(whole(number)?)?),
    }
}

impl Client for OwlClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        self.binary.send(0x03, self.reads[read], &[&owl_id(person)]).map(|_| ())
    }

    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let [change] = changes else {
            self.write_many(changes)?;
            return Ok(0);
        };
        let statement = self.writes[change.kind()];
        match change {
            Change::Follow { follower, followed, at } => {
                let (follower, followed) = (owl_id(*follower), owl_id(*followed));
                let id = format!("{follower}>{followed}");
                let params = [Param::Text(&id), Param::Text(&follower), Param::Text(&followed), Param::Whole(*at)];
                self.binary.write(statement, &params)?;
            }
            Change::Unfollow { follower, followed } => {
                let id = format!("{}>{}", owl_id(*follower), owl_id(*followed));
                self.binary.write(statement, &[Param::Text(&id)])?;
            }
            Change::Rename { person, name } => {
                self.binary.write(statement, &[Param::Text(&owl_id(*person)), Param::Text(name)])?;
            }
        }
        Ok(0)
    }

    fn state(&mut self) -> Result<State> {
        let mut state = State::default();
        for row in self.rows("follows.select { a: .follower.id, b: .followed.id, at }")? {
            state.follows.push((person(&row["a"])?, person(&row["b"])?, whole(&row["at"])?));
        }
        for row in self.rows("people.select { id, name, n: .followers.count() }")? {
            state.people.push((person(&row["id"])?, text(&row["name"])?.to_string(), whole(&row["n"])?));
        }
        Ok(state)
    }
}

pub struct PostgresClient {
    client: postgres::Client,
    reads: Vec<postgres::Statement>,
    one: Vec<postgres::Statement>,
    many: Vec<postgres::Statement>,
}

impl PostgresClient {
    pub fn connect(relaxed: bool) -> Result<Self> {
        let mut client =
            postgres::Client::connect("host=127.0.0.1 port=55432 user=postgres dbname=postgres", postgres::NoTls)?;
        if relaxed {
            client.batch_execute("SET synchronous_commit = off")?;
        }
        let mut prepare = |statements: &[&str]| -> Result<Vec<postgres::Statement>> {
            statements.iter().map(|sql| Ok(client.prepare(sql)?)).collect()
        };
        // The hops are quickest asked by set.
        let reads: Vec<&str> =
            READS[..MIXED].iter().zip([0, 0, 0, 2]).map(|(read, form)| read.postgres[form].1).collect();
        let reads = prepare(&reads)?;
        let one = prepare(&[
            include_str!("../queries/follow.pg.sql"),
            include_str!("../queries/unfollow.pg.sql"),
            include_str!("../queries/rename.pg.sql"),
        ])?;
        let many = prepare(&[
            include_str!("../queries/follow_many.pg.sql"),
            include_str!("../queries/unfollow_many.pg.sql"),
            include_str!("../queries/rename_many.pg.sql"),
        ])?;
        Ok(Self { client, reads, one, many })
    }
}

impl Client for PostgresClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        self.client.query(&self.reads[read], &[&(person as i32)])?;
        Ok(())
    }

    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let made = if let [change] = changes {
            let statement = &self.one[change.kind()];
            match change {
                Change::Follow { follower, followed, at } => {
                    self.client.execute(statement, &[&(*follower as i32), &(*followed as i32), at])
                }
                Change::Unfollow { follower, followed } => {
                    self.client.execute(statement, &[&(*follower as i32), &(*followed as i32)])
                }
                Change::Rename { person, name } => self.client.execute(statement, &[&(*person as i32), name]),
            }
        } else {
            // A list for each column.
            let (mut one, mut two, mut times, mut names) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for change in changes {
                match change {
                    Change::Follow { follower, followed, at } => {
                        one.push(*follower as i32);
                        two.push(*followed as i32);
                        times.push(*at);
                    }
                    Change::Unfollow { follower, followed } => {
                        one.push(*follower as i32);
                        two.push(*followed as i32);
                    }
                    Change::Rename { person, name } => {
                        one.push(*person as i32);
                        names.push(name.as_str());
                    }
                }
            }
            let statement = &self.many[changes[0].kind()];
            match changes[0] {
                Change::Follow { .. } => self.client.execute(statement, &[&one, &two, &times]),
                Change::Unfollow { .. } => self.client.execute(statement, &[&one, &two]),
                Change::Rename { .. } => self.client.execute(statement, &[&one, &names]),
            }
        }?;
        ensure!(made == changes.len() as u64, "{made} rows changed of {}", changes.len());
        Ok(0)
    }

    fn state(&mut self) -> Result<State> {
        let mut state = State::default();
        for row in self.client.query("SELECT follower, followed, at FROM follows", &[])? {
            state.follows.push((row.get::<_, i32>(0) as u32, row.get::<_, i32>(1) as u32, row.get(2)));
        }
        let people = "SELECT id, name, (SELECT count(*) FROM follows WHERE followed = id) FROM people";
        for row in self.client.query(people, &[])? {
            state.people.push((row.get::<_, i32>(0) as u32, row.get(1), row.get(2)));
        }
        Ok(state)
    }
}

pub struct Neo4jClient(Bolt);

impl Neo4jClient {
    pub fn connect() -> Result<Self> {
        Ok(Self(Bolt::connect("127.0.0.1:57687")?))
    }
}

/// The form of r1 to r4 that is quickest in Neo4j: r2 goes by the index, which
/// is level for people of few follows and twenty times quicker for many.
const CYPHER: [usize; MIXED] = [0, 2, 0, 0];

impl Client for Neo4jClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        self.0.run(READS[read].cypher[CYPHER[read]].1, &json!({ "p1": person }), false).map(|_| ())
    }

    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let one = [
            include_str!("../queries/follow.cypher"),
            include_str!("../queries/unfollow.cypher"),
            include_str!("../queries/rename.cypher"),
        ];
        let many = [
            include_str!("../queries/follow_many.cypher"),
            include_str!("../queries/unfollow_many.cypher"),
            include_str!("../queries/rename_many.cypher"),
        ];
        let (cypher, parameters) = if let [change] = changes {
            let parameters = match change {
                Change::Follow { follower, followed, at } => json!({ "p1": follower, "p2": followed, "p3": at }),
                Change::Unfollow { follower, followed } => json!({ "p1": follower, "p2": followed }),
                Change::Rename { person, name } => json!({ "p1": person, "p2": name }),
            };
            (one[change.kind()], parameters)
        } else {
            let row = |change: &Change| match change {
                Change::Follow { follower, followed, at } => json!([follower, followed, at]),
                Change::Unfollow { follower, followed } => json!([follower, followed]),
                Change::Rename { person, name } => json!([person, name]),
            };
            (many[changes[0].kind()], json!({ "rows": changes.iter().map(row).collect::<Vec<_>>() }))
        };
        let mut again = 0;
        loop {
            match self.0.run(cypher, &parameters, true) {
                Ok(_) => return Ok(again),
                // As its own clients do with an error of this kind, such as
                // two writers each waiting for the other.
                Err(error) if error.to_string().contains("Neo.TransientError") && again < 1_000 => {
                    self.0.reset()?;
                    again += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn state(&mut self) -> Result<State> {
        let mut state = State::default();
        let follows = "MATCH (a:Person)-[f:FOLLOWS]->(b) WHERE f.follower = a.id
                       RETURN a.id AS a, b.id AS b, f.at AS at";
        for row in self.0.run(follows, &json!({}), false)?.rows()? {
            state.follows.push((person(&row["a"])?, person(&row["b"])?, whole(&row["at"])?));
        }
        let people = "MATCH (p:Person) RETURN p.id AS id, p.name AS name, COUNT { (p)<-[:FOLLOWS]-() } AS n";
        for row in self.0.run(people, &json!({}), false)?.rows()? {
            state.people.push((person(&row["id"])?, text(&row["name"])?.to_string(), whole(&row["n"])?));
        }
        Ok(state)
    }
}

pub struct DgraphClient {
    client: Dgraph,
    before: u64,
    relaxed: bool,
}

/// The form of r1 to r4 that is quickest in Dgraph.
const DQL: [usize; MIXED] = [0, 0, 0, 0];

impl DgraphClient {
    /// `before` is a person's uid less their number.
    pub fn connect(before: u64, relaxed: bool) -> Result<Self> {
        Ok(Self { client: Dgraph::connect("http://127.0.0.1:59080")?, before, relaxed })
    }

    fn uid(&self, person: u32) -> u64 {
        self.before + u64::from(person)
    }

    fn person(&self, uid: &Json) -> Result<u32> {
        let uid = u64::from_str_radix(text(uid)?.trim_start_matches("0x"), 16)?;
        Ok(u32::try_from(uid - self.before)?)
    }
}

impl Client for DgraphClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        let vars = [("$p1".to_string(), format!("{:#x}", self.uid(person)))].into();
        let query = READS[read].dql[DQL[read]].1.to_string();
        let request = Request { query, vars, read_only: true, best_effort: self.relaxed, ..Default::default() };
        self.client.query(request).map(|_| ())
    }

    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let (mut set, mut del) = (String::new(), String::new());
        for change in changes {
            match change {
                Change::Follow { follower, followed, at } => writeln!(
                    set,
                    "<{:#x}> <follows> <{:#x}> (at={at}) .",
                    self.uid(*follower),
                    self.uid(*followed)
                )?,
                Change::Unfollow { follower, followed } => {
                    writeln!(del, "<{:#x}> <follows> <{:#x}> .", self.uid(*follower), self.uid(*followed))?
                }
                Change::Rename { person, name } => writeln!(set, "<{:#x}> <name> \"{name}\" .", self.uid(*person))?,
            }
        }
        let mutation = Mutation { set_nquads: set.into_bytes(), del_nquads: del.into_bytes(), ..Default::default() };
        let mut again = 0;
        loop {
            let request = Request { mutations: vec![mutation.clone()], commit_now: true, ..Default::default() };
            match self.client.query(request) {
                Ok(_) => return Ok(again),
                // As its manual says to do.
                Err(error)
                    if again < 1_000
                        && error.downcast_ref::<tonic::Status>().is_some_and(|s| s.code() == tonic::Code::Aborted) =>
                {
                    again += 1
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn state(&mut self) -> Result<State> {
        let mut state = State::default();
        let mut after = self.before;
        loop {
            let query = format!(
                "{{ q(func: has(name), first: 5000, after: {after:#x}) {{
                      uid name n: count(~follows) follows @facets(at) {{ uid }} }} }}"
            );
            let answer = self.client.query(Request { query, read_only: true, ..Default::default() })?.json;
            let answer: Json = serde_json::from_slice(&answer)?;
            let rows = answer["q"].as_array().context("an answer without rows")?;
            for row in rows {
                let follower = self.person(&row["uid"])?;
                state.people.push((follower, text(&row["name"])?.to_string(), whole(&row["n"])?));
                for followed in row["follows"].as_array().into_iter().flatten() {
                    state.follows.push((follower, self.person(&followed["uid"])?, whole(&followed["follows|at"])?));
                }
                after = self.uid(follower);
            }
            if rows.len() < 5000 {
                return Ok(state);
            }
        }
    }
}
