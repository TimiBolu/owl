//! A value bound to a `$name` is data: a query asked with one answers as it
//! does with the value written in it. So does a query given a name first.

use owl_db::storage::RustStore;
use owl_db::{bind_parameters, execute_oql_file, parse_oql, parse_oql_file, Document, OQLQuery, QueryExecutor, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema nodes { id: String, boss: Optional(Ref(nodes)) as staff, name: String, rank: Integer }
schema links { id: String, from: Ref(nodes) as out, to: Ref(nodes) as into, cost: Integer, tags: List(String) }
"#;

/// Where `Q` stands for a query that reads `$p1`, and what is asked of it.
const NAMED: &str = "links.where { .from == $p1 }";

/// Each with the ids it gives when `$p1` is "a".
const QUERIES: &[(&str, &[&str])] = &[
    // An id among what the rows of a query refer to.
    ("nodes.where { .id in Q.to }.select { id }", &["b", "c"]),
    ("nodes.where { !(.id in Q.to) }.select { id }", &["a", "d"]),
    ("nodes.where { .id in (Q.to) }.select { id }", &["b", "c"]),
    ("nodes.where { .id in Q.to.id }.select { id }", &["b", "c"]),
    ("nodes.where { .id in Q.to.boss }.select { id }", &["a", "b"]),
    ("nodes.where { .id in Q.to.boss.id }.select { id }", &["a", "b"]),
    ("nodes.where { .name in Q.to.name }.select { id }", &["b", "c"]),
    ("nodes.where { .id in Q.where { .cost > 1 }.to }.select { id }", &["c"]),
    ("nodes.where { .id in Q.sort { .cost.desc }.limit(1).to }.select { id }", &["c"]),
    ("nodes.where { contains(Q.to, .id) }.select { id }", &["b", "c"]),
    ("nodes.where { Q.to contains .id }.select { id }", &["b", "c"]),
    ("nodes.where { Q.sort { .cost }.first().to == .id }.select { id }", &["b"]),
    ("nodes.where { .id == Q.sort { .cost }.first().to }.select { id }", &["b"]),
    ("nodes.where { .id == Q.sort { .cost }.first().to.boss }.select { id }", &["a"]),
    ("nodes.where { .rank == Q.sort { .cost }.first().to.rank }.select { id }", &["b"]),
    // A reference among them.
    ("nodes.where { .boss in Q.to }.select { id }", &["c", "d"]),
    ("links.where { .to in Q.to }.select { id }", &["ab", "ac", "bc"]),
    ("nodes.where { .boss == Q.sort { .cost }.first().to }.select { id }", &["c"]),
    // Kept, counted and joined.
    ("nodes.where { .id == \"d\" }.select { id: join(Q.sort { .cost }.to.name, \"+\") }", &["B+C"]),
    ("nodes.where { .id == \"d\" }.select { id: Q.sort { .cost }.first().to.name }", &["B"]),
    ("nodes.where { .rank < Q.to.count() }.select { id }", &["a", "b"]),
    ("nodes.where { .rank == Q.to.rank.max() }.select { id }", &["c"]),
    ("nodes.where { \"red\" in Q.tags && .rank == 0 }.select { id }", &["a"]),
    ("nodes.where { .id in nodes.where { .id == $p1 }.out.to }.select { id }", &["b", "c"]),
    ("nodes.where { .id in nodes.where { .id == $p1 }.staff.id }.select { id }", &["b"]),
    // Through what refers to the rows of a query, a step or more.
    ("nodes.where { .id in Q.to.out.to }.select { id }", &["c", "d"]),
    ("nodes.where { .id in Q.to.staff.staff.id }.select { id }", &["d"]),
    ("nodes.where { .id in nodes.where { .id == $p1 }.staff.out.to }.select { id }", &["c"]),
    ("nodes.where { .id in nodes.where { .id == $p1 }.first().out.to }.select { id }", &["b", "c"]),
    ("nodes.where { .id == nodes.where { .id == $p1 }.first().boss }.select { id }", &[]),
    ("nodes.where { .id == \"d\" }.select { id: join(nodes.where { .id == $p1 }.staff.staff.name, \"+\") }", &["C"]),
    // From the row in hand.
    ("nodes.where { contains(.out.where { .from != $p1 }.to, \"d\") }.select { id }", &["c"]),
    ("nodes.where { \"d\" in .staff.where { .id != $p1 }.out.to }.select { id }", &["b"]),
    ("nodes.where { \"d\" in .out.where { .from != $p1 }.to }.select { id }", &["c"]),
    ("nodes.where { .out.where { .from != $p1 }.to.name contains \"D\" }.select { id }", &["c"]),
    ("nodes.where { .out.where { .from != $p1 }.first().to == \"d\" }.select { id }", &["c"]),
];

fn ids(rows: Result<Vec<Document>, String>) -> Result<Vec<String>, String> {
    let id = |row: &Document| match row.fields.get("id") {
        Some(Value::String(id)) => id.to_string(),
        Some(other) => format!("{other:?}"),
        None => row.id.to_string(),
    };
    let mut ids: Vec<String> = rows?.iter().map(id).collect();
    ids.sort();
    Ok(ids)
}

fn ask(executor: &QueryExecutor<RustStore>, query: &OQLQuery) -> Result<Vec<String>, String> {
    ids(executor.execute_query(query).map_err(|error| error.to_string()))
}

#[test]
fn a_bound_value_and_a_named_query_answer_as_written_out() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&home.path().join("bound.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
    for text in [
        r#"nodes.insert { id: "a", name: "A", rank: 0 }"#,
        r#"nodes.insert { id: "b", name: "B", rank: 1, boss: "a" }"#,
        r#"nodes.insert { id: "c", name: "C", rank: 2, boss: "b" }"#,
        r#"nodes.insert { id: "d", name: "D", rank: 3, boss: "c" }"#,
        r#"links.insert { id: "ab", from: "a", to: "b", cost: 1, tags: ["red"] }"#,
        r#"links.insert { id: "ac", from: "a", to: "c", cost: 2, tags: ["blue"] }"#,
        r#"links.insert { id: "bc", from: "b", to: "c", cost: 3, tags: [] }"#,
        r#"links.insert { id: "cd", from: "c", to: "d", cost: 4, tags: [] }"#,
    ] {
        ask(&executor, &parse_oql(text).unwrap()).unwrap_or_else(|error| panic!("{text}: {error}"));
    }
    let given = HashMap::from([("p1".to_string(), Value::String("a".into()))]);
    let mut wrong = Vec::new();
    for (text, expected) in QUERIES {
        let expected = Ok(expected.iter().map(|id| id.to_string()).collect::<Vec<_>>());
        let mut check = |how: &str, found: Result<Vec<String>, String>| {
            if found != expected {
                wrong.push(format!("{how}: {text}\n    {found:?}, not {expected:?}"));
            }
        };
        let whole = text.replace('Q', NAMED);
        let written = whole.replace("$p1", "\"a\"");
        check("written", parse_oql(&written).map_err(|e| format!("{e:?}")).and_then(|query| ask(&executor, &query)));
        check(
            "bound",
            parse_oql(&whole)
                .map_err(|e| format!("{e:?}"))
                .and_then(|query| ask(&executor, &bind_parameters(&query, &given).unwrap())),
        );
        if text.contains('Q') {
            let script = format!("mine = {}\n{}", NAMED.replace("$p1", "\"a\""), text.replace('Q', "mine"));
            check(
                "named",
                parse_oql_file(&script)
                    .map_err(|e| format!("{e:?}"))
                    .and_then(|file| {
                        let done = execute_oql_file(&file, &executor).map_err(|e| e.to_string())?;
                        ids(if done.errors.is_empty() { Ok(done.rows) } else { Err(done.errors.join("; ")) })
                    }),
            );
        }
    }
    assert!(wrong.is_empty(), "{} answered otherwise:\n{}", wrong.len(), wrong.join("\n"));
}
