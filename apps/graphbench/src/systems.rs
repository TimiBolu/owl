//! The systems, each loaded with the graph and asked by its own protocol.

use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::started::Started;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value as Json;
use std::io::Write;
use std::path::Path;
use storefront::{engines::Owl, wire};

/// An answer as rows of text, so that every system's can be compared.
pub type Rows = Vec<Vec<String>>;

pub trait System {
    fn name(&self) -> &'static str;

    /// The ways this system has of asking a read.
    fn forms(&self, read: &Read) -> &'static [Form];

    /// Whether it can sort by a count and then by something else. Dgraph
    /// cannot, so which of those with equal counts come first is its choice.
    fn orders_ties(&self) -> bool {
        true
    }

    /// Allow answers that may be out of date, or stop. `false` when the system
    /// has no such reads.
    fn relax(&mut self, _on: bool) -> bool {
        false
    }

    /// Ask, wait for the whole answer, and leave it undecoded.
    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()>;

    /// Ask, and decode the answer.
    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows>;
}

/// Rows to a commit while loading.
pub const BATCH: usize = 5_000;

pub struct OwlServer {
    client: wire::Binary,
    statements: Vec<Vec<u32>>,
    server: wire::Server,
}

pub fn owl_id(person: u32) -> String {
    format!("p{person:06}")
}

impl OwlServer {
    pub fn load(folder: &Path, graph: &Graph) -> Result<Self> {
        use owl_db::Value;
        let path = folder.join("graph.owl");
        {
            let owl = Owl::open_with(&path, include_str!("../schema.oql"))?;
            let text = |value: String| Value::String(value.into());
            let everyone: Vec<u32> = (1..=graph.people).collect();
            for batch in everyone.chunks(BATCH) {
                let row = |person: &u32| {
                    [
                        ("id".to_string(), text(owl_id(*person))),
                        ("name".to_string(), text(name(*person))),
                        ("joined".to_string(), Value::Integer(joined(*person))),
                    ]
                    .into_iter()
                    .collect()
                };
                owl.insert_rows("people", batch.iter().map(row).collect())?;
            }
            for batch in graph.follows.chunks(BATCH) {
                let row = |follow: &crate::graph::Follow| {
                    let (follower, followed) = (owl_id(follow.follower), owl_id(follow.followed));
                    [
                        ("id".to_string(), text(format!("{follower}>{followed}"))),
                        ("follower".to_string(), text(follower)),
                        ("followed".to_string(), text(followed)),
                        ("at".to_string(), Value::Integer(follow.at)),
                    ]
                    .into_iter()
                    .collect()
                };
                owl.insert_rows("follows", batch.iter().map(row).collect())?;
            }
            // PostgreSQL is vacuumed and analysed after its load.
            owl.compact_and_reclaim()?;
        }
        let server = wire::serve(&path)?;
        let stream = std::net::TcpStream::connect(server.binary)?;
        stream.set_nodelay(true)?;
        let mut client = wire::Binary(stream);
        let statements = READS
            .iter()
            .map(|read| {
                read.oql.iter().map(|(file, oql)| client.prepare(oql).with_context(|| file.to_string())).collect()
            })
            .collect::<Result<_>>()?;
        Ok(Self { client, statements, server })
    }

    /// Where it answers its binary protocol, and HTTP.
    pub fn addresses(&self) -> (std::net::SocketAddr, String) {
        (self.server.binary, self.server.http.clone())
    }

    fn send(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Vec<u8>> {
        let ids: Vec<String> = people.iter().map(|person| owl_id(*person)).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.client.send(0x03, self.statements[read][form], &ids)
    }
}

impl System for OwlServer {
    fn name(&self) -> &'static str {
        "Owl"
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        read.oql
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        self.send(read, form, people).map(|_| ())
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        let bytes = self.send(read, form, people)?;
        // A person's id is a number in the others.
        rows_of(&READS[read], serde_json::from_slice(&bytes)?, |value| match value {
            Json::String(text) => match text.strip_prefix('p').and_then(|digits| digits.parse::<u32>().ok()) {
                Some(person) => person.to_string(),
                None => text.clone(),
            },
            other => other.to_string(),
        })
    }
}

/// The rows of an answer in JSON, with the fields in the order of the read.
pub fn rows_of(read: &Read, rows: Vec<Json>, text: impl Fn(&Json) -> String) -> Result<Rows> {
    rows.iter()
        .map(|row| match row {
            Json::Object(held) if read.fields.is_empty() => {
                ensure!(held.len() == 1, "one number was expected, not {row}");
                Ok(held.values().map(&text).collect())
            }
            Json::Object(held) => read
                .fields
                .iter()
                .map(|field| held.get(*field).map(&text).ok_or_else(|| anyhow!("{row} has no {field}")))
                .collect(),
            one => Ok(vec![text(one)]),
        })
        .collect()
}

pub struct PostgresServer {
    client: postgres::Client,
    statements: Vec<Vec<postgres::Statement>>,
    _server: Started,
}

impl PostgresServer {
    pub fn load(graph: &Graph) -> Result<Self> {
        let server = Started::new("postgres", &[])?;
        let mut client = postgres::Client::connect(
            "host=127.0.0.1 port=55432 user=postgres dbname=postgres",
            postgres::NoTls,
        )?;
        client.batch_execute(include_str!("../schema.pg.sql"))?;
        let mut people = client.copy_in("COPY people FROM STDIN")?;
        for person in 1..=graph.people {
            writeln!(people, "{person}\t{}\t{}", name(person), joined(person))?;
        }
        people.finish()?;
        let mut follows = client.copy_in("COPY follows FROM STDIN")?;
        for follow in &graph.follows {
            writeln!(follows, "{}\t{}\t{}", follow.follower, follow.followed, follow.at)?;
        }
        follows.finish()?;
        client.batch_execute(include_str!("../indexes.pg.sql"))?;
        client.batch_execute("VACUUM ANALYZE")?;
        let statements = READS
            .iter()
            .map(|read| {
                read.postgres
                    .iter()
                    .map(|(file, sql)| client.prepare(sql).with_context(|| file.to_string()))
                    .collect()
            })
            .collect::<Result<_>>()?;
        Ok(Self { client, statements, _server: server })
    }

    fn send(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Vec<postgres::Row>> {
        let ids: Vec<i32> = people.iter().map(|person| *person as i32).collect();
        let ids: Vec<&(dyn postgres::types::ToSql + Sync)> =
            ids.iter().map(|id| id as &(dyn postgres::types::ToSql + Sync)).collect();
        Ok(self.client.query(&self.statements[read][form], &ids)?)
    }
}

impl System for PostgresServer {
    fn name(&self) -> &'static str {
        "PostgreSQL"
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        read.postgres
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        self.send(read, form, people).map(|_| ())
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        use postgres::types::Type;
        self.send(read, form, people)?
            .iter()
            .map(|row| {
                (0..row.len())
                    .map(|at| {
                        Ok(match *row.columns()[at].type_() {
                            Type::INT4 => row.try_get::<_, i32>(at)?.to_string(),
                            Type::INT8 => row.try_get::<_, i64>(at)?.to_string(),
                            Type::TEXT => row.try_get::<_, String>(at)?,
                            ref other => bail!("a column of type {other}"),
                        })
                    })
                    .collect()
            })
            .collect()
    }
}
