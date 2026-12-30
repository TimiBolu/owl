//! Neo4j, over Bolt.

use crate::bolt::{Answer, Bolt};
use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::started::Started;
use crate::systems::{rows_of, Rows, System, BATCH};
use anyhow::Result;
use serde_json::{json, Value as Json};
use std::time::{Duration, Instant};

/// Connect, once the server is ready, and make ids unique.
pub fn connect() -> Result<Bolt> {
    // The port answers a little before the database does.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let made = Bolt::connect("127.0.0.1:57687").and_then(|mut bolt| {
            bolt.run("CREATE CONSTRAINT FOR (p:Person) REQUIRE p.id IS UNIQUE", &json!({}), true)?;
            Ok(bolt)
        });
        match made {
            Ok(bolt) => return Ok(bolt),
            Err(error) if Instant::now() > deadline => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

pub struct Neo4jServer {
    bolt: Bolt,
    _server: Started,
}

impl Neo4jServer {
    pub fn load(graph: &Graph) -> Result<Self> {
        let server = Started::new("neo4j", &[])?;
        let mut bolt = connect()?;
        let everyone: Vec<u32> = (1..=graph.people).collect();
        for batch in everyone.chunks(BATCH) {
            let rows: Vec<Json> =
                batch.iter().map(|person| json!([person, name(*person), joined(*person)])).collect();
            let create = "UNWIND $rows AS row CREATE (:Person {id: row[0], name: row[1], joined: row[2]})";
            bolt.run(create, &json!({ "rows": rows }), true)?;
        }
        for batch in graph.follows.chunks(BATCH) {
            let rows: Vec<Json> =
                batch.iter().map(|follow| json!([follow.follower, follow.followed, follow.at])).collect();
            let create = "UNWIND $rows AS row MATCH (a:Person {id: row[0]}), (b:Person {id: row[1]})
                          CREATE (a)-[:FOLLOWS {follower: row[0], at: row[2]}]->(b)";
            bolt.run(create, &json!({ "rows": rows }), true)?;
        }
        // An index is on what a relationship holds, not on where it starts, so
        // the follower's id is held too: the newest are then together, as the
        // indexes of Owl and PostgreSQL have them.
        bolt.run("CREATE INDEX FOR ()-[f:FOLLOWS]-() ON (f.follower, f.at)", &json!({}), true)?;
        // The plans go by the counts and indexes there are now.
        bolt.run("CALL db.awaitIndexes()", &json!({}), true)?;
        bolt.run("CALL db.prepareForReplanning()", &json!({}), true)?;
        Ok(Self { bolt, _server: server })
    }

    fn send(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Answer> {
        let parameters = match people {
            [one] => json!({ "p1": one }),
            _ => json!({ "p1": people[0], "p2": people[1] }),
        };
        self.bolt.run(READS[read].cypher[form].1, &parameters, false)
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
        let rows = self.send(read, form, people)?.rows()?;
        rows_of(&READS[read], rows, |value| match value {
            Json::String(text) => text.clone(),
            other => other.to_string(),
        })
    }
}
