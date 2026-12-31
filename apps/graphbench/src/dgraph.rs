//! Dgraph, over gRPC. The part of its interface the benchmark uses is written
//! out from `api.proto` of dgraph-io/dgo so that building needs no `protoc`.

use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::started::Started;
use crate::systems::{rows_of, Rows, System, BATCH};
use anyhow::{ensure, Context, Result};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::fmt::Write;
use tonic::client::Grpc;
use tonic::codec::ProstCodec;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Channel;

#[derive(Clone, PartialEq, prost::Message)]
pub struct Request {
    #[prost(string, tag = "4")]
    pub query: String,
    #[prost(map = "string, string", tag = "5")]
    pub vars: HashMap<String, String>,
    #[prost(bool, tag = "6")]
    pub read_only: bool,
    #[prost(bool, tag = "7")]
    pub best_effort: bool,
    #[prost(message, repeated, tag = "12")]
    pub mutations: Vec<Mutation>,
    #[prost(bool, tag = "13")]
    pub commit_now: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Mutation {
    #[prost(bytes = "vec", tag = "3")]
    pub set_nquads: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub del_nquads: Vec<u8>,
    #[prost(string, tag = "9")]
    pub cond: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Response {
    #[prost(bytes = "vec", tag = "1")]
    pub json: Vec<u8>,
    #[prost(map = "string, string", tag = "12")]
    pub uids: HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Operation {
    #[prost(string, tag = "1")]
    schema: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Payload {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

pub struct Dgraph {
    runtime: tokio::runtime::Runtime,
    grpc: Grpc<Channel>,
}

impl Dgraph {
    pub fn connect(address: &'static str) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let channel = runtime.block_on(Channel::from_static(address).tcp_nodelay(true).connect())?;
        Ok(Self { runtime, grpc: Grpc::new(channel).max_decoding_message_size(1 << 30) })
    }

    fn call<Asked, Answer>(&mut self, path: &'static str, asked: Asked) -> Result<Answer>
    where
        Asked: prost::Message + 'static,
        Answer: prost::Message + Default + 'static,
    {
        let grpc = &mut self.grpc;
        self.runtime.block_on(async {
            grpc.ready().await?;
            let codec = ProstCodec::<Asked, Answer>::default();
            Ok(grpc.unary(tonic::Request::new(asked), PathAndQuery::from_static(path), codec).await?.into_inner())
        })
    }

    pub fn alter(&mut self, schema: &str) -> Result<()> {
        let _: Payload = self.call("/api.Dgraph/Alter", Operation { schema: schema.into() })?;
        Ok(())
    }

    pub fn query(&mut self, request: Request) -> Result<Response> {
        self.call("/api.Dgraph/Query", request)
    }
}

pub struct DgraphServer {
    client: Dgraph,
    /// A person's uid less this is their number.
    pub before: u64,
    /// Whether to read without asking Zero what the latest commit is.
    best_effort: bool,
    _server: Started,
}

/// Uids set aside for the people, as Zero requires of whoever chooses them.
/// A person's uid is their id: it is what Dgraph finds a node by with no
/// index between, and what its own clients keep.
fn lease(people: u32) -> Result<u64> {
    let url = format!("http://localhost:56080/assign?what=uids&num={people}");
    let output = std::process::Command::new("curl").args(["-fsS", &url]).output()?;
    ensure!(output.status.success(), "no uids: {}", String::from_utf8_lossy(&output.stderr));
    let leased: Json = serde_json::from_slice(&output.stdout)?;
    let first = leased["startId"].as_str().and_then(|first| first.parse::<u64>().ok());
    Ok(first.with_context(|| format!("no uids in {leased}"))? - 1)
}

impl DgraphServer {
    /// `survive` is `filesystem`, to flush every commit, or Dgraph's default,
    /// `process`.
    pub fn load(graph: &Graph, survive: &str) -> Result<Self> {
        let server = Started::new("dgraph", &[survive])?;
        let mut client = Dgraph::connect("http://127.0.0.1:59080")?;
        client.alter("name: string .\njoined: int .\nfollows: [uid] @reverse .")?;
        let before = lease(graph.people)?;
        let uid = |person: u32| before + u64::from(person);
        let mut add = |set_nquads: String| {
            let mutations = vec![Mutation { set_nquads: set_nquads.into_bytes(), ..Default::default() }];
            client.query(Request { mutations, commit_now: true, ..Default::default() })
        };
        let everyone: Vec<u32> = (1..=graph.people).collect();
        for batch in everyone.chunks(BATCH) {
            let mut quads = String::new();
            for person in batch {
                let (id, name, joined) = (uid(*person), name(*person), joined(*person));
                writeln!(quads, "<{id:#x}> <name> \"{name}\" .\n<{id:#x}> <joined> \"{joined}\" .")?;
            }
            add(quads)?;
        }
        for batch in graph.follows.chunks(BATCH) {
            let mut quads = String::new();
            for follow in batch {
                let (follower, followed) = (uid(follow.follower), uid(follow.followed));
                writeln!(quads, "<{follower:#x}> <follows> <{followed:#x}> (at={}) .", follow.at)?;
            }
            add(quads)?;
        }
        Ok(Self { client, before, best_effort: false, _server: server })
    }

    fn send(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Vec<u8>> {
        let uid = |(at, person): (usize, &u32)| {
            (format!("$p{}", at + 1), format!("{:#x}", self.before + u64::from(*person)))
        };
        let vars = people.iter().enumerate().map(uid).collect();
        let query = READS[read].dql[form].1.to_string();
        Ok(self.client.query(Request { query, vars, read_only: true, best_effort: self.best_effort, ..Default::default() })?.json)
    }
}

impl System for DgraphServer {
    fn name(&self) -> &'static str {
        "Dgraph"
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        read.dql
    }

    fn orders_ties(&self) -> bool {
        false
    }

    fn relax(&mut self, on: bool) -> bool {
        self.best_effort = on;
        true
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        self.send(read, form, people).map(|_| ())
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        let mut answer: Json = serde_json::from_slice(&self.send(read, form, people)?)?;
        let mut rows = |block: &str| answer[block].as_array_mut().map(std::mem::take);
        let rows = match READS[read].name {
            // The followed are inside the follower, each with the time of the
            // follow beside its own fields.
            "r2" => {
                let mut follower = rows("q").context("an answer without rows")?;
                let follows = follower.first_mut().and_then(|row| row["follows"].as_array_mut());
                let mut rows = follows.map(std::mem::take).unwrap_or_default();
                for row in &mut rows {
                    row["at"] = row["follows|at"].take();
                }
                rows
            }
            // `s1` to `s6` hold somebody on a path of so many steps, where
            // there is one.
            "r9" if READS[read].dql[form].0 == "r9_from_both_ends.dql" => (1..=6)
                .find(|steps| rows(&format!("s{steps}")).is_some_and(|met| !met.is_empty()))
                .map(|steps| serde_json::json!({ "steps": steps }))
                .into_iter()
                .collect(),
            // A path comes with its weight, which is its length. There is no
            // block at all where there is no path.
            "r9" => rows("_path_")
                .unwrap_or_default()
                .iter()
                .map(|path| serde_json::json!({ "steps": path["_weight_"] }))
                .collect(),
            _ => rows("q").context("an answer without rows")?,
        };
        let before = self.before;
        rows_of(&READS[read], rows, |value| match value {
            Json::String(text) => match text.strip_prefix("0x").and_then(|uid| u64::from_str_radix(uid, 16).ok()) {
                Some(uid) => (uid - before).to_string(),
                None => text.clone(),
            },
            Json::Number(number) => match number.as_f64() {
                // A sum is given as a fraction, `3.000000`.
                Some(whole) if number.is_f64() && whole.fract() == 0.0 => format!("{whole:.0}"),
                _ => number.to_string(),
            },
            other => other.to_string(),
        })
    }
}
