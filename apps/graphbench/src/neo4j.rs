//! Neo4j, over Bolt.

use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::started::Started;
use crate::systems::{rows_of, Rows, System, BATCH};
use anyhow::Result;
use neo4rs::{query, BoltType};
use serde_json::{Map, Value as Json};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

pub fn connect(runtime: &Runtime) -> Result<neo4rs::Graph> {
    runtime.block_on(async {
        // The port answers a little before the database does.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let graph = neo4rs::Graph::new("bolt://127.0.0.1:57687", "", "")?;
            let made = graph.run(query("CREATE CONSTRAINT FOR (p:Person) REQUIRE p.id IS UNIQUE")).await;
            match made {
                Ok(_) => return Ok(graph),
                Err(error) if Instant::now() > deadline => return Err(anyhow::Error::from(error)),
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    })
}

pub struct Neo4jServer {
    runtime: Runtime,
    graph: neo4rs::Graph,
    _server: Started,
}

impl Neo4jServer {
    pub fn load(graph: &Graph) -> Result<Self> {
        let server = Started::new("neo4j", &[])?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = connect(&runtime)?;
        let run = |cypher: &str, rows: Vec<Vec<BoltType>>| {
            runtime.block_on(client.run(query(cypher).param("rows", rows)))
        };
        let everyone: Vec<u32> = (1..=graph.people).collect();
        for batch in everyone.chunks(BATCH) {
            let row = |person: &u32| vec![(*person).into(), name(*person).into(), joined(*person).into()];
            run(
                "UNWIND $rows AS row CREATE (:Person {id: row[0], name: row[1], joined: row[2]})",
                batch.iter().map(row).collect(),
            )?;
        }
        for batch in graph.follows.chunks(BATCH) {
            let row = |follow: &crate::graph::Follow| {
                vec![follow.follower.into(), follow.followed.into(), follow.at.into()]
            };
            run(
                "UNWIND $rows AS row MATCH (a:Person {id: row[0]}), (b:Person {id: row[1]})
                 CREATE (a)-[:FOLLOWS {at: row[2]}]->(b)",
                batch.iter().map(row).collect(),
            )?;
        }
        // The plans go by the counts and indexes there are now.
        runtime.block_on(async {
            client.run(query("CALL db.awaitIndexes()")).await?;
            client.run(query("CALL db.prepareForReplanning()")).await
        })?;
        Ok(Self { runtime, graph: client, _server: server })
    }

    fn send(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Vec<neo4rs::Row>> {
        let mut asked = query(READS[read].cypher[form].1).param("p1", people[0]);
        if let Some(second) = people.get(1) {
            asked = asked.param("p2", *second);
        }
        self.runtime.block_on(async {
            let mut stream = self.graph.execute(asked).await?;
            let mut rows = Vec::new();
            while let Some(row) = stream.next().await? {
                rows.push(row);
            }
            Ok(rows)
        })
    }
}

impl System for Neo4jServer {
    fn name(&self) -> &'static str {
        "Neo4j"
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        read.cypher
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        self.send(read, form, people).map(|_| ())
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        let rows = self.send(read, form, people)?;
        let rows = rows.iter().map(|row| Ok(Json::Object(row.to::<Map<String, Json>>()?)));
        rows_of(&READS[read], rows.collect::<Result<_>>()?, |value| match value {
            Json::String(text) => text.clone(),
            other => other.to_string(),
        })
    }
}
