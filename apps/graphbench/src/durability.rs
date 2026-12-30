//! Whether a commit is on disk before the client is told of it.
//!
//! Documentation says this for some systems and not for others, so it is
//! measured. One client that waits for each commit cannot share a flush with
//! anybody, so a system that flushes before it answers makes the disk flush
//! at least once for every commit, and commits no faster than the disk can.

use crate::dgraph::{Dgraph, Mutation, Request};
use anyhow::{ensure, Context, Result};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use storefront::{load::machine, wire};

const WARM_UP: Duration = Duration::from_secs(3);
/// Java compiles what it finds it runs often, which takes longer.
const JAVA_WARM_UP: Duration = Duration::from_secs(25);

/// Adds one person, by a new id, and returns once that is acknowledged.
type Add = Box<dyn FnMut(&str) -> Result<()>>;

/// A server started by its script, stopped when this is dropped.
struct Started(&'static str);

impl Started {
    fn script(name: &str, arguments: &[&str]) -> Result<()> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("servers").join(format!("{name}.sh"));
        let status = Command::new(&path).args(arguments).stdout(std::process::Stdio::null()).status()?;
        ensure!(status.success(), "{} {arguments:?} failed", path.display());
        Ok(())
    }

    fn new(name: &'static str, setting: &[&str]) -> Result<Self> {
        Self::script(name, &[&["start"], setting].concat())?;
        Ok(Self(name))
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Err(error) = Self::script(self.0, &["stop"]) {
            eprintln!("{error}");
        }
    }
}

fn owl(folder: &Path) -> Result<(Add, Box<dyn std::any::Any>)> {
    let server = wire::serve(&folder.join("people.owl"))?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let client = owl_client::Client::builder(&server.http).build();
    runtime.block_on(client.script("schema people { id: String, name: String }"))?;
    let stream = std::net::TcpStream::connect(server.binary)?;
    stream.set_nodelay(true)?;
    let mut binary = wire::Binary(stream);
    let insert = binary.prepare("people.insert { id: $p1, name: $p2 }")?;
    let add = move |id: &str| binary.send(0x05, insert, &[id, "Ada"]).map(|_| ());
    Ok((Box::new(add), Box::new(server)))
}

fn postgres(synchronous: &'static str) -> Result<(Add, Box<dyn std::any::Any>)> {
    let server = Started::new("postgres", &[])?;
    let mut client = postgres::Client::connect(
        "host=127.0.0.1 port=55432 user=postgres dbname=postgres",
        postgres::NoTls,
    )?;
    client.batch_execute(&format!(
        "CREATE TABLE people (id text PRIMARY KEY, name text NOT NULL); SET synchronous_commit = {synchronous}"
    ))?;
    let insert = client.prepare("INSERT INTO people VALUES ($1, $2)")?;
    let add = move |id: &str| {
        ensure!(client.execute(&insert, &[&id, &"Ada"])? == 1);
        Ok(())
    };
    Ok((Box::new(add), Box::new(server)))
}

fn sqlite(folder: &Path, synchronous: &'static str) -> Result<(Add, Box<dyn std::any::Any>)> {
    let connection = rusqlite::Connection::open(folder.join("people.sqlite"))?;
    connection.execute_batch(&format!(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = {synchronous};
         CREATE TABLE people (id TEXT PRIMARY KEY, name TEXT NOT NULL) WITHOUT ROWID"
    ))?;
    let add = move |id: &str| {
        ensure!(connection.prepare_cached("INSERT INTO people VALUES (?1, 'Ada')")?.execute([id])? == 1);
        Ok(())
    };
    Ok((Box::new(add), Box::new(())))
}

fn mongodb(journal: bool) -> Result<(Add, Box<dyn std::any::Any>)> {
    use mongodb::{bson::doc, options::WriteConcern};
    let server = Started::new("mongodb", &[])?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let uri = "mongodb://127.0.0.1:57017/?directConnection=true";
    let client = runtime.block_on(mongodb::Client::with_uri_str(uri))?;
    let people = client.database("graph").collection("people");
    let concern = WriteConcern::builder().w(mongodb::options::Acknowledgment::Nodes(1)).journal(journal).build();
    let add = move |id: &str| {
        let insert = people.insert_one(doc! { "_id": id, "name": "Ada" }).write_concern(concern.clone());
        runtime.block_on(async { insert.await })?;
        Ok(())
    };
    Ok((Box::new(add), Box::new(server)))
}

fn neo4j() -> Result<(Add, Box<dyn std::any::Any>)> {
    let server = Started::new("neo4j", &[])?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let graph = runtime.block_on(async {
        // The port answers a little before the database does.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let graph = neo4rs::Graph::new("bolt://127.0.0.1:57687", "", "")?;
            let made = graph.run(neo4rs::query("CREATE CONSTRAINT FOR (p:Person) REQUIRE p.id IS UNIQUE")).await;
            match made {
                Ok(_) => return Ok(graph),
                Err(error) if Instant::now() > deadline => return Err(anyhow::Error::from(error)),
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    })?;
    let add = move |id: &str| {
        let create = neo4rs::query("CREATE (:Person {id: $id, name: $name})").param("id", id).param("name", "Ada");
        runtime.block_on(graph.run(create))?;
        Ok(())
    };
    Ok((Box::new(add), Box::new(server)))
}

fn dgraph(survive: &'static str) -> Result<(Add, Box<dyn std::any::Any>)> {
    let server = Started::new("dgraph", &[survive])?;
    let mut client = Dgraph::connect("http://127.0.0.1:59080")?;
    client.alter("id: string @index(exact) @upsert .\nname: string .")?;
    let add = move |id: &str| {
        // As a key is kept unique in Dgraph: look, and write if it is free.
        client.query(Request {
            query: "query q($id: string) { found as var(func: eq(id, $id)) }".into(),
            vars: [("$id".to_string(), id.to_string())].into(),
            mutations: vec![Mutation {
                set_nquads: format!("_:p <id> \"{id}\" .\n_:p <name> \"Ada\" .").into(),
                cond: "@if(eq(len(found), 0))".into(),
                ..Mutation::default()
            }],
            commit_now: true,
            ..Request::default()
        })?;
        Ok(())
    };
    Ok((Box::new(add), Box::new(server)))
}

pub fn run(seconds: u64, only: &[String]) -> Result<()> {
    let folder = storefront::scratch()?;
    let at = |name: &str| -> Result<std::path::PathBuf> {
        let path = folder.path().join(name);
        std::fs::create_dir_all(&path)?;
        Ok(path)
    };
    type Start<'a> = Box<dyn Fn() -> Result<(Add, Box<dyn std::any::Any>)> + 'a>;
    let systems: Vec<(&str, Start)> = vec![
        ("Owl", Box::new(|| owl(&at("owl")?))),
        ("PostgreSQL", Box::new(|| postgres("on"))),
        ("PostgreSQL, relaxed", Box::new(|| postgres("off"))),
        ("SQLite", Box::new(|| sqlite(&at("full")?, "FULL"))),
        ("SQLite, relaxed", Box::new(|| sqlite(&at("normal")?, "NORMAL"))),
        ("MongoDB", Box::new(|| mongodb(true))),
        ("MongoDB, relaxed", Box::new(|| mongodb(false))),
        ("Neo4j", Box::new(neo4j)),
        ("Dgraph", Box::new(|| dgraph("filesystem"))),
        ("Dgraph, relaxed", Box::new(|| dgraph("process"))),
    ];
    println!(
        "{:<22} {:>10} {:>9} {:>9} {:>14} {:>14}",
        "one client", "commits/s", "p50 ms", "p99 ms", "flushes/commit", "KiB/commit"
    );
    for (name, start) in systems {
        if !only.is_empty() && !only.iter().any(|part| name.contains(part.as_str())) {
            continue;
        }
        let (mut add, server) = start().with_context(|| format!("starting {name}"))?;
        let mut made = 0;
        let mut commit = || {
            made += 1;
            add(&format!("p{made:09}"))
        };
        let warm = Instant::now() + if name == "Neo4j" { JAVA_WARM_UP } else { WARM_UP };
        while Instant::now() < warm {
            commit().with_context(|| name.to_string())?;
        }
        let mut times = Vec::new();
        let (before, began) = (machine(), Instant::now());
        while began.elapsed() < Duration::from_secs(seconds) {
            let asked = Instant::now();
            commit().with_context(|| name.to_string())?;
            times.push(asked.elapsed().as_secs_f64() * 1e3);
        }
        let (took, after) = (began.elapsed().as_secs_f64(), machine());
        times.sort_by(f64::total_cmp);
        let count = times.len() as f64;
        println!(
            "{name:<22} {:>10.0} {:>9.3} {:>9.3} {:>14.2} {:>14.1}",
            count / took,
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            (after.2 - before.2) / count,
            (after.1 - before.1) / count / 1024.0
        );
        drop(add);
        drop(server);
    }
    Ok(())
}
