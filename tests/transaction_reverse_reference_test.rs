//! A transaction sees its own writes through its references, both ways:
//! inside it, after inserts, updates and deletes, a query answers as it will
//! once the transaction has committed.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema nodes { id: String, parent: Ref(nodes)?, name: String }
schema links { id: String, from: Ref(nodes), to: Ref(nodes), index(.from), index(.to) }
"#;

const QUERIES: &[&str] = &[
    "nodes.sort { .id.asc }.select { id, n: .nodes.count(), l: .links.count() }",
    "nodes.sort { .id.asc }.select { id, under: .nodes.sort { .id.asc }.select { id, name } }",
    "nodes.sort { .id.asc }.select { id, under: .nodes, out: .links }",
    "nodes.sort { .id.asc }.walk(.nodes).select { id, name, d: ._depth }",
    "nodes.sort { .id.asc }.walk(.links.to).select { id, d: ._depth }",
    "nodes.where { .nodes.count() > 0 }.sort { .id.asc }.select { id }",
    "nodes.sort { .id.asc }.select { id, up: .parent.name, over: .parent.parent.name }",
    "nodes.sort { .id.asc }.walk(.parent).select { id, d: ._depth }",
    "links.sort { .id.asc }.select { id, from: .from.name, to: .to.name }",
    "links.where { .to.name == \"F\" }.select { id }",
];

const BEFORE: &[&str] = &[
    r#"nodes.insert { id: "a", name: "A" }"#,
    r#"nodes.insert { id: "b", name: "B", parent: "a" }"#,
    r#"nodes.insert { id: "c", name: "C", parent: "a" }"#,
    r#"nodes.insert { id: "d", name: "D", parent: "b" }"#,
    r#"links.insert { id: "l1", from: "a", to: "b" }"#,
    r#"links.insert { id: "l2", from: "b", to: "c" }"#,
];

const CASES: &[(&str, &[&str])] = &[
    (
        "insert under a stored row",
        &[r#"nodes.insert { id: "e", name: "E", parent: "a" }"#],
    ),
    (
        "insert a row and others under it",
        &[
            r#"nodes.insert { id: "e", name: "E", parent: "a" }"#,
            r#"nodes.insert { id: "g", name: "G", parent: "e" }"#,
            r#"nodes.insert { id: "f", name: "F", parent: "e" }"#,
            r#"links.insert { id: "l3", from: "e", to: "f" }"#,
        ],
    ),
    (
        "move a row",
        &[r#"nodes.where { .id == "d" }.update { parent: "c" }"#],
    ),
    (
        "rename a referring row",
        &[r#"nodes.where { .id == "b" }.update { name: "B2" }"#],
    ),
    (
        "point at nothing",
        &[r#"nodes.where { .id == "c" }.update { parent: null }"#],
    ),
    (
        "delete a referring row",
        &[r#"links.where { .id == "l1" }.delete"#],
    ),
    // Allowed only because the delete of the link before it is seen.
    (
        "delete a referred row",
        &[
            r#"links.where { .id == "l2" }.delete"#,
            r#"nodes.where { .id == "c" }.delete"#,
        ],
    ),
    (
        "insert, then delete",
        &[
            r#"nodes.insert { id: "e", name: "E", parent: "a" }"#,
            r#"nodes.where { .id == "e" }.delete"#,
        ],
    ),
];

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<Document> {
    executor
        .execute_query(&parse_oql(text).unwrap())
        .unwrap_or_else(|error| panic!("{text}: {error}"))
}

/// A value with the fields of each object in one order: a row not yet
/// committed keeps them in the order they were written.
fn ordered(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut parts: Vec<String> = fields
                .iter()
                .map(|(name, value)| format!("{name}: {}", ordered(value)))
                .collect();
            parts.sort();
            format!("{{{}}}", parts.join(", "))
        }
        Value::List(items) => {
            let parts: Vec<String> = items.iter().map(ordered).collect();
            format!("[{}]", parts.join(", "))
        }
        other => format!("{other:?}"),
    }
}

/// What a query gives for each row.
fn shown(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<String> {
    run(executor, text)
        .iter()
        .map(|row| {
            let mut fields: Vec<String> = row
                .fields
                .iter()
                .map(|(name, value)| format!("{name}={}", ordered(value)))
                .collect();
            fields.sort();
            fields.join(" ")
        })
        .collect()
}

#[test]
fn a_transaction_sees_its_writes_through_references() {
    let mut wrong = Vec::new();
    for (case, writes) in CASES {
        let home = TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(home.path().join("db.owl"), 64 << 20).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store);
        execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
        for text in BEFORE {
            run(&executor, text);
        }
        let inside = executor
            .store()
            .in_transaction(1, || {
                for text in *writes {
                    run(&executor, text);
                }
                Ok(QUERIES
                    .iter()
                    .map(|q| shown(&executor, q))
                    .collect::<Vec<_>>())
            })
            .unwrap();
        for (query, inside) in QUERIES.iter().zip(inside) {
            let after = shown(&executor, query);
            if inside != after {
                wrong.push(format!(
                    "{case}: {query}\n  inside {inside:?}\n  after  {after:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
